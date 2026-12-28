//! The `constant_condition` rule: reports a condition that is always or
//! never true — a `WHERE` (of a `SELECT`, `UPDATE` or `DELETE`), `JOIN …
//! ON`, `HAVING` or aggregate `FILTER (WHERE …)` condition, any `AND` / `OR`
//! / `NOT` argument inside one, and the parts of a `CASE WHEN` condition.
//! Always true, it filters nothing; never true (FALSE or NULL), it keeps no
//! row (or, as an `OR` argument, is dead code).
//!
//! Two proofs report:
//!
//! - The planner's: a condition (a whole one, or an argument of its
//!   top-level `AND`) `eval_const_expressions` certainly folds to a
//!   constant — immutable operators and functions of constants: `1 = 1`,
//!   `'a' = 'b'`, `false`. See
//!   [`typedpg_analyzer::PgCatalog::condition_constant`].
//! - The analyzer's: a built-in comparison or `IN` list decided by what is
//!   known of its operands where it is evaluated — a column's CHECK
//!   constraints, domain or enum, and the conditions holding there (an
//!   earlier `AND` argument, an enclosing `WHERE`): `status = 'actve'` when
//!   `status` is one of `'active'`, `'inactive'`; `n < 0` under `CHECK (n >=
//!   0)`; `a = 2` after `a = 1 AND`; `x = x` on a column never NULL. See
//!   [`typedpg_analyzer::QueryView::condition_fact`]. A `BETWEEN` whose
//!   lower bound is above its upper one is never true. An `EXISTS` whose
//!   subquery always returns a row (an aggregate without `GROUP BY`, no
//!   `FROM`, `VALUES`) is always true. The message says what decides it.
//!
//! A `CASE WHEN` condition decided as a whole is
//! `unreachable_case_branch`'s finding (the branch, or the ones after it,
//! is never taken); this rule reports the decided parts of one that isn't.
//! An always-true whole `WHERE` of an `UPDATE` or `DELETE` is
//! `unbounded_write`'s: the statement writes every row.
//! Comparisons with a `NULL` literal are `null_comparison`'s, and `IS [NOT]
//! NULL` tests `redundant_null_check`'s.
//!
//! The bare `ON true` of a `JOIN LATERAL … ON true` is the syntax's way to
//! join without a condition, and is not reported.
//!
//! The fix removes a whole `WHERE` the planner folds to true from a
//! `SELECT`, and a whole `HAVING` folded to true from a query with a `GROUP
//! BY` (a `HAVING` without one makes the query grouped: one row for the
//! whole input, which removing it would change). Nothing else has a fix —
//! an always-true `AND` argument, a `WHERE` of an `UPDATE` or `DELETE`
//! (without it, `unbounded_write` reports the statement), a condition that
//! is never true (what the query meant is not what it does), what only
//! the analyzer's facts decide, and a condition reading a parameter (its
//! removal would change the statement's parameters).

use std::collections::HashSet;

use typedpg_analyzer::{ConditionReason, ProKind};
use typedpg_pg_query::NodeRef;
use typedpg_pg_query::ast::{
    AConstValue, AExprKind, BoolExprType, CaseWhen, LimitOption, Node, Node as N, RangeVar,
    SelectStmt, SetOperation, SubLinkType,
};

use super::{
    but_distinct_from, condition_span, ends_condition, leftmost_start, node_span, operator_name,
    scan_until,
};
use crate::{Ctx, RawFinding, SqlEdit};

/// The clause a condition is in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Clause {
    /// A `SELECT`'s `WHERE`.
    Where,
    /// A `HAVING`, with whether the query has a `GROUP BY`.
    Having { grouped: bool },
    /// An `UPDATE`'s or `DELETE`'s `WHERE`.
    WriteWhere,
    /// A `JOIN … ON`.
    On,
    /// An aggregate's `FILTER (WHERE …)`.
    Filter,
}

impl Clause {
    fn keyword(self) -> &'static str {
        match self {
            Clause::Where | Clause::WriteWhere | Clause::Filter => "WHERE",
            Clause::Having { .. } => "HAVING",
            Clause::On => "ON",
        }
    }
}

pub(super) fn findings(ctx: &Ctx<'_>) -> Vec<RawFinding> {
    let searched = searched_whens(ctx);
    let mut out = Vec::new();
    for (node, _) in ctx.tree.nodes() {
        match node {
            NodeRef::SelectStmt(sel) => {
                condition(ctx, sel.where_clause.as_ref(), Clause::Where, &mut out);
                condition(
                    ctx,
                    sel.having_clause.as_ref(),
                    Clause::Having {
                        grouped: !sel.group_clause.is_empty(),
                    },
                    &mut out,
                );
            }
            NodeRef::UpdateStmt(stmt) => {
                let qual = stmt.where_clause.as_ref();
                write_condition(ctx, stmt.relation.as_deref(), qual, &mut out);
            }
            NodeRef::DeleteStmt(stmt) => {
                let qual = stmt.where_clause.as_ref();
                write_condition(ctx, stmt.relation.as_deref(), qual, &mut out);
            }
            NodeRef::JoinExpr(join) => {
                condition(ctx, join.quals.as_ref(), Clause::On, &mut out);
            }
            NodeRef::FuncCall(call) => {
                condition(ctx, call.agg_filter.as_ref(), Clause::Filter, &mut out);
            }
            NodeRef::CaseWhen(when) => {
                let pointer: *const CaseWhen = when;
                // A WHEN decided as a whole is `unreachable_case_branch`'s.
                if let Some(expr) = when.expr.as_ref()
                    && searched.contains(&pointer)
                    && condition_value(ctx, expr).is_none()
                    && ctx.view.case_when_reached(when.location) != Some(false)
                    && ctx.view.case_when_passed(when.location) != Some(false)
                {
                    semantic(ctx, expr, &HashSet::new(), &mut out);
                }
            }
            _ => {}
        }
    }
    out
}

/// The `WHERE` of an `UPDATE` or `DELETE` of `relation`. One always true as a
/// whole is `unbounded_write`'s: the statement writes every row.
fn write_condition(
    ctx: &Ctx<'_>,
    relation: Option<&RangeVar>,
    qual: Option<&Node>,
    out: &mut Vec<RawFinding>,
) {
    let unbounded = qual.is_some_and(|q| always_true(ctx, q).is_some())
        && relation.is_some_and(|r| super::unbounded_write::writes_every_row(ctx, r));
    if !unbounded {
        condition(ctx, qual, Clause::WriteWhere, out);
    }
}

/// Why the condition `qual` is always true, when it is: in words, or `""`
/// for one the planner folds.
pub(super) fn always_true(ctx: &Ctx<'_>, qual: &Node) -> Option<String> {
    match condition_value(ctx, qual)? {
        (true, reason) => Some(reason.unwrap_or_default()),
        (false, _) => None,
    }
}

/// The `WHEN`s of searched `CASE`s (`CASE WHEN cond …`), not of simple
/// ones (`CASE x WHEN v …`, whose `WHEN` holds a value).
fn searched_whens(ctx: &Ctx<'_>) -> HashSet<*const CaseWhen> {
    let mut out = HashSet::new();
    for (node, _) in ctx.tree.nodes() {
        if let NodeRef::CaseExpr(case) = node
            && case.arg.is_none()
        {
            for arg in &case.args {
                if let Some(N::CaseWhen(when)) = arg {
                    out.insert(&**when as *const CaseWhen);
                }
            }
        }
    }
    out
}

fn condition(ctx: &Ctx<'_>, qual: Option<&Node>, clause: Clause, out: &mut Vec<RawFinding>) {
    let Some(qual) = qual else {
        return;
    };
    // The nodes the planner's proof reported: the analyzer's says nothing
    // more inside them.
    let mut reported: HashSet<*const Node> = HashSet::new();
    let constant = |node: &Node| {
        // A comparison with a NULL literal is `null_comparison`'s.
        if compares_with_null(ctx, node) {
            return None;
        }
        ctx.catalog.condition_constant(node)
    };
    // Each argument of a top-level AND on its own: one constant argument
    // among others is reported, not the whole condition.
    if let N::BoolExpr(and) = qual
        && and.boolop == BoolExprType::AndExpr
    {
        for arg in and.args.iter().flatten() {
            if let Some(value) = constant(arg)
                && let Some(span) = condition_span(ctx, arg, false)
            {
                reported.insert(arg);
                out.push(finding(span, value, clause, Vec::new()));
            }
        }
        semantic(ctx, qual, &reported, out);
        return;
    }
    let value = constant(qual);
    // `JOIN LATERAL … ON true`: the join condition the syntax requires.
    let lateral_true = clause == Clause::On
        && value == Some(true)
        && matches!(qual, N::AConst(c) if matches!(c.val, Some(AConstValue::Boolean(_))));
    if lateral_true {
        return;
    }
    let Some(value) = value else {
        semantic(ctx, qual, &reported, out);
        return;
    };
    let Some((keyword, span)) = clause_span(ctx, qual, clause.keyword()) else {
        return;
    };
    let end = span.end;
    // A parameter only the condition reads (in a branch the folding drops)
    // would leave the statement's parameters.
    let removable = value
        && !reads_parameter(qual.to_ref())
        && match clause {
            Clause::Where => true,
            Clause::Having { grouped } => grouped,
            Clause::WriteWhere | Clause::On | Clause::Filter => false,
        };
    let fix = match keyword {
        // From the end of the token before the keyword: ` WHERE true` goes,
        // what follows stays.
        Some(index) if removable && index > 0 => vec![SqlEdit {
            range: ctx.tokens[index - 1].end..end,
            text: String::new(),
        }],
        _ => Vec::new(),
    };
    out.push(finding(span, value, clause, fix));
}

/// The span of the clause whose condition is `qual`, from its `keyword` on,
/// and the token the keyword is (none found: the condition's alone).
pub(super) fn clause_span(
    ctx: &Ctx<'_>,
    qual: &Node,
    keyword: &str,
) -> Option<(Option<usize>, std::ops::Range<usize>)> {
    let start = leftmost_start(qual)?;
    // The keyword before the condition and any parentheses around it.
    let index = ctx
        .tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| token.end <= start)
        .rfind(|(_, token)| ctx.sql[token.start..token.end].eq_ignore_ascii_case(keyword))
        .map(|(index, _)| index);
    // Scanned from the keyword, so parentheses around the condition are
    // part of it.
    let (from, scanned) =
        index.map_or((start, start), |i| (ctx.tokens[i].start, ctx.tokens[i].end));
    let (end, _) = scan_until(ctx, scanned, but_distinct_from(ends_condition));
    Some((index, from..end.max(start + 1)))
}

/// Whether `node` reads a parameter anywhere.
fn reads_parameter(node: NodeRef<'_>) -> bool {
    matches!(node, NodeRef::ParamRef(_)) || node.children().into_iter().any(reads_parameter)
}

/// What the analyzer's proof says of the parts of `qual`: each
/// comparison, `IN` list and `EXISTS` under its `AND` / `OR` / `NOT`, but
/// not inside a node `reported` already.
fn semantic(
    ctx: &Ctx<'_>,
    qual: &Node,
    reported: &HashSet<*const Node>,
    out: &mut Vec<RawFinding>,
) {
    let mut stack = vec![(qual, true)];
    while let Some((node, whole)) = stack.pop() {
        if reported.contains(&(node as *const Node)) {
            continue;
        }
        if let N::BoolExpr(b) = node {
            stack.extend(b.args.iter().flatten().rev().map(|a| (a, false)));
            continue;
        }
        // What the planner folds is the other proof's (reported at the top
        // level, or a constant expression written on purpose).
        if ctx.catalog.condition_constant(node).is_some() {
            continue;
        }
        let Some((value, reason)) = leaf_value(ctx, node) else {
            continue;
        };
        let Some(span) = condition_span(ctx, node, whole) else {
            continue;
        };
        let help = match value {
            true => "remove it, or fix what it was meant to test",
            false if matches!(node, N::AExpr(e) if e.kind == AExprKind::AexprBetween) => {
                "swap the bounds, or write BETWEEN SYMMETRIC, which takes them in any order"
            }
            false => "fix the condition (a mistyped value?), or remove it",
        };
        out.push(RawFinding {
            span,
            message: format!(
                "{reason}, so this condition is {}",
                if value { "always true" } else { "never true" }
            ),
            help: Some(help.to_owned()),
            fix: Vec::new(),
        });
    }
}

/// What the analyzer proved of the comparison, `IN` list or `EXISTS`
/// `node`: always true (`true`) or never true, and why, in words.
fn leaf_value(ctx: &Ctx<'_>, node: &Node) -> Option<(bool, String)> {
    match node {
        N::AExpr(expr)
            if matches!(
                expr.kind,
                AExprKind::AexprOp | AExprKind::AexprIn | AExprKind::AexprBetween
            ) =>
        {
            // A comparison with a NULL literal is `null_comparison`'s.
            if compares_with_null(ctx, node) {
                return None;
            }
            let fact = ctx.view.condition_fact(expr.location)?;
            let reason = match &fact.reason {
                ConditionReason::InvertedBounds => {
                    let Some(N::List(bounds)) = expr.rexpr.as_ref() else {
                        return None;
                    };
                    let [Some(low), Some(high)] = bounds.items.as_slice() else {
                        return None;
                    };
                    format!(
                        "BETWEEN's lower bound {} is above its upper bound {}",
                        operand_text(ctx, low)?,
                        operand_text(ctx, high)?
                    )
                }
                ConditionReason::SelfComparison => {
                    let subject = operand_text(ctx, expr.lexpr.as_ref()?)?;
                    if fact.value {
                        format!("{subject} is compared with itself and is never NULL here")
                    } else {
                        format!("{subject} is compared with itself")
                    }
                }
                ConditionReason::Known {
                    left,
                    known,
                    source,
                } => {
                    let operand = if *left { &expr.lexpr } else { &expr.rexpr };
                    let subject = operand_text(ctx, operand.as_ref()?)?;
                    match source {
                        Some(source) => format!("{subject} is {known} ({source})"),
                        None => format!("{subject} is {known} where this is evaluated"),
                    }
                }
            };
            Some((fact.value, reason))
        }
        N::SubLink(sub) if sub.sub_link_type == SubLinkType::ExistsSublink => {
            let Some(N::SelectStmt(select)) = sub.subselect.as_ref() else {
                return None;
            };
            always_returns_a_row(ctx, select)
                .then(|| (true, "the EXISTS subquery always returns a row".to_owned()))
        }
        _ => None,
    }
}

/// Whether condition `node` is always (`true`) or never true — and why,
/// when the analyzer's facts decide it: the planner folds it, or its parts
/// decide it (each part is judged knowing what the ones before it say) —
/// an `AND` with a part never true or every part always true, an `OR` with
/// a part always true or every part never true, a `NOT` of a part always
/// true.
pub(super) fn condition_value(ctx: &Ctx<'_>, node: &Node) -> Option<(bool, Option<String>)> {
    if let Some(value) = ctx.catalog.condition_constant(node) {
        return Some((value, None));
    }
    match node {
        N::BoolExpr(b) => {
            let parts: Vec<Option<(bool, Option<String>)>> = b
                .args
                .iter()
                .flatten()
                .map(|a| condition_value(ctx, a))
                .collect();
            if b.boolop == BoolExprType::NotExpr {
                return match parts.as_slice() {
                    [Some((true, reason))] => Some((false, reason.clone())),
                    _ => None,
                };
            }
            let decisive = b.boolop == BoolExprType::OrExpr;
            if let Some(Some((value, reason))) = parts
                .iter()
                .find(|p| matches!(p, Some((v, _)) if *v == decisive))
            {
                return Some((*value, reason.clone()));
            }
            if !parts.is_empty()
                && parts
                    .iter()
                    .all(|p| matches!(p, Some((v, _)) if *v != decisive))
            {
                let reason = parts.iter().flatten().find_map(|(_, r)| r.clone());
                return Some((!decisive, reason));
            }
            None
        }
        _ => leaf_value(ctx, node).map(|(value, reason)| (value, Some(reason))),
    }
}

/// The text of an operand, for a message: as written (a `$name`
/// parameter stays `$name`), in backquotes.
fn operand_text(ctx: &Ctx<'_>, node: &Node) -> Option<String> {
    let text = ctx.written(node_span(ctx, node.to_ref())?);
    (!text.is_empty()).then(|| format!("`{text}`"))
}

/// Whether `select`, an `EXISTS` subquery, returns a row whatever the
/// data: one `VALUES` row or more, no `FROM` and no `WHERE`, or an
/// aggregate of its own level without `GROUP BY` or `HAVING` — with no
/// set-returning call that may make none, and no `LIMIT` or `OFFSET`
/// that may drop it.
fn always_returns_a_row(ctx: &Ctx<'_>, select: &SelectStmt) -> bool {
    if select.op != SetOperation::SetopNone
        || select.limit_offset.is_some()
        || select.limit_option == LimitOption::WithTies
        || select.into_clause.is_some()
        || !select.locking_clause.is_empty()
    {
        return false;
    }
    let limited = select.limit_count.as_ref().is_some_and(|count| {
        !matches!(count, N::AConst(c)
            if !c.isnull && matches!(&c.val, Some(AConstValue::Integer(i)) if i.ival >= 1))
    });
    if limited || may_return_a_set(ctx, NodeRef::SelectStmt(select)) {
        return false;
    }
    if !select.values_lists.is_empty() {
        return true;
    }
    if select.having_clause.is_some() || !select.group_clause.is_empty() {
        return false;
    }
    // Without FROM, a WHERE may drop the one row; an aggregate's one group
    // is there whatever WHERE drops.
    (select.from_clause.is_empty() && select.where_clause.is_none())
        || (!select.from_clause.is_empty() && own_aggregate(ctx, select))
}

/// The names of a function or operator name list.
fn name_parts(nodes: &[Option<Node>]) -> Vec<&str> {
    nodes
        .iter()
        .filter_map(|n| match n {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        })
        .collect()
}

/// Whether a call under `node` may return a set (any overload of the name,
/// an unresolved one too), outside nested queries.
fn may_return_a_set(ctx: &Ctx<'_>, node: NodeRef<'_>) -> bool {
    let mut stack: Vec<NodeRef<'_>> = node.children().collect();
    while let Some(n) = stack.pop() {
        match n {
            NodeRef::SelectStmt(_) | NodeRef::SubLink(_) => continue,
            NodeRef::FuncCall(call) => {
                let names = name_parts(&call.funcname);
                let procs = match names.as_slice() {
                    [name] => ctx.catalog.find_functions(None, name),
                    [schema, name] => ctx.catalog.find_functions(Some(schema), name),
                    _ => return true,
                };
                if procs.is_empty() || procs.iter().any(|p| p.proretset) {
                    return true;
                }
            }
            NodeRef::AExpr(e) => {
                if let Some(name) = operator_name(e) {
                    let set_returning = ctx.catalog.pg_operator().values().any(|o| {
                        o.oprname == name
                            && o.oprcode
                                .and_then(|code| ctx.catalog.pg_proc().get(&code))
                                .is_none_or(|p| p.proretset)
                    });
                    if set_returning {
                        return true;
                    }
                }
            }
            _ => {}
        }
        stack.extend(n.children());
    }
    false
}

/// Whether `select`'s target list calls an aggregate of `select`'s own
/// level (no `OVER`, every overload of the name an aggregate, its
/// arguments reading no outer query's column): the query then yields one
/// row per group, and one group without `GROUP BY`.
fn own_aggregate(ctx: &Ctx<'_>, select: &SelectStmt) -> bool {
    let mut stack: Vec<NodeRef<'_>> = select
        .target_list
        .iter()
        .flatten()
        .map(|n| n.to_ref())
        .collect();
    while let Some(n) = stack.pop() {
        match n {
            NodeRef::SelectStmt(_) | NodeRef::SubLink(_) => continue,
            NodeRef::FuncCall(call) if call.over.is_none() => {
                let names = name_parts(&call.funcname);
                let procs = match names.as_slice() {
                    [name] => ctx.catalog.find_functions(None, name),
                    [schema, name] => ctx.catalog.find_functions(Some(schema), name),
                    _ => Vec::new(),
                };
                let aggregate =
                    !procs.is_empty() && procs.iter().all(|p| p.prokind == ProKind::Aggregate);
                if aggregate && !reads_outer(ctx, NodeRef::FuncCall(call)) {
                    return true;
                }
            }
            _ => {}
        }
        stack.extend(n.children());
    }
    false
}

/// Whether a column reference under `node` binds to an enclosing query
/// level, or isn't known to bind.
fn reads_outer(ctx: &Ctx<'_>, node: NodeRef<'_>) -> bool {
    if let NodeRef::ColumnRef(c) = node {
        return ctx
            .view
            .column_ref_binding(c.location)
            .is_none_or(|b| b.outer);
    }
    node.children().any(|c| reads_outer(ctx, c))
}

/// Whether `node` holds an operator call or `IN` list with a `NULL`
/// literal operand, which `null_comparison` reports.
fn compares_with_null(ctx: &Ctx<'_>, node: &Node) -> bool {
    let is_null = |n: Option<&Node>| n.is_some_and(|n| super::is_null_literal(ctx, n));
    match node {
        N::AExpr(expr) => {
            is_null(expr.lexpr.as_ref())
                || is_null(expr.rexpr.as_ref())
                || matches!(expr.rexpr.as_ref(), Some(N::List(list))
                    if list.items.iter().any(|item| is_null(item.as_ref())))
                || expr
                    .lexpr
                    .as_ref()
                    .is_some_and(|n| compares_with_null(ctx, n))
                || expr
                    .rexpr
                    .as_ref()
                    .is_some_and(|n| compares_with_null(ctx, n))
        }
        N::BoolExpr(expr) => expr
            .args
            .iter()
            .flatten()
            .any(|n| compares_with_null(ctx, n)),
        _ => false,
    }
}

fn finding(
    span: std::ops::Range<usize>,
    value: bool,
    clause: Clause,
    fix: Vec<SqlEdit>,
) -> RawFinding {
    let (message, help) = if value {
        let help = match clause {
            Clause::On => "remove it, or use a CROSS JOIN",
            Clause::Where | Clause::Having { .. } | Clause::WriteWhere | Clause::Filter => {
                "remove it"
            }
        };
        ("condition is always true: it filters nothing", help)
    } else {
        let help = match clause {
            Clause::On => "the join matches no row: check the condition",
            Clause::Having { .. } => "no group passes it: check the condition",
            Clause::Where | Clause::WriteWhere | Clause::Filter => {
                "no row passes it: check the condition"
            }
        };
        ("condition is never true", help)
    };
    RawFinding {
        span,
        message: message.to_owned(),
        help: Some(help.to_owned()),
        fix,
    }
}

#[cfg(test)]
mod tests {
    use typedpg_analyzer::PgCatalog;

    use crate::Rule;
    use crate::rules::test_support::{catalog, fixed, lint_rule};

    const RULE: Rule = Rule::ConstantCondition;

    #[test]
    fn a_where_that_is_always_true_is_removed() {
        let db = catalog();
        for (sql, expected) in [
            ("SELECT id FROM users WHERE true", "SELECT id FROM users"),
            (
                "SELECT id FROM users WHERE 1 = 1 ORDER BY id",
                "SELECT id FROM users ORDER BY id",
            ),
            (
                "SELECT id FROM users WHERE (2 > 1) LIMIT 1",
                "SELECT id FROM users LIMIT 1",
            ),
            (
                "SELECT id FROM users WHERE 'a' <> 'b' GROUP BY id",
                "SELECT id FROM users GROUP BY id",
            ),
            (
                "SELECT id FROM users WHERE 1 IS DISTINCT FROM 2 ORDER BY id",
                "SELECT id FROM users ORDER BY id",
            ),
            (
                "SELECT id FROM (SELECT id FROM users WHERE true) s",
                "SELECT id FROM (SELECT id FROM users) s",
            ),
            (
                "SELECT count(*) FROM users GROUP BY name HAVING 1 < 2",
                "SELECT count(*) FROM users GROUP BY name",
            ),
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(
                findings[0].message,
                "condition is always true: it filters nothing"
            );
            assert_eq!(fixed(sql, &findings), expected, "{sql}");
        }
    }

    #[test]
    fn what_has_no_fix() {
        let db = catalog();
        for sql in [
            // One argument of an AND.
            "SELECT id FROM users WHERE name = 'x' AND 1 = 1",
            // A HAVING without GROUP BY groups the query.
            "SELECT 1 FROM users HAVING true",
            // An UPDATE's or DELETE's.
            "UPDATE users SET name = 'x' WHERE id = 1 AND 1 = 1",
            "DELETE FROM users WHERE 1 = 2",
            // A JOIN's ON.
            "SELECT u.id FROM users u JOIN users v ON 1 = 1",
            // The folded-away branch reads the statement's only parameter.
            "SELECT id FROM users WHERE CASE WHEN 1 = 1 THEN true ELSE name = $1 END",
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert!(findings[0].fix.is_empty(), "{sql}: {findings:?}");
        }
    }

    /// An UPDATE or DELETE writing every row is `unbounded_write`'s.
    #[test]
    fn a_write_whose_where_is_always_true_is_reported_once() {
        let db = catalog();
        for sql in [
            "UPDATE users SET name = 'x' WHERE true",
            "DELETE FROM users WHERE 1 = 1",
            "DELETE FROM users WHERE id = id",
        ] {
            assert_eq!(lint_rule(&db, sql, RULE).len(), 0, "{sql}");
            let findings = lint_rule(&db, sql, Rule::UnboundedWrite);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
        }
    }

    #[test]
    fn a_between_with_inverted_bounds_is_reported() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE DOMAIN score AS int;
             CREATE TABLE t (n int, m numeric, f float8, r float4, d date, s text, c score);
             CREATE FUNCTION vadd(int, int) RETURNS int LANGUAGE sql VOLATILE
                 AS 'SELECT $1 + (random() * 20)::int';
             CREATE OPERATOR <+> (LEFTARG = int, RIGHTARG = int, FUNCTION = vadd);",
        )
        .unwrap();
        for (sql, span, message) in [
            (
                "SELECT n FROM t WHERE n BETWEEN 10 AND 1",
                "n BETWEEN 10 AND 1",
                "BETWEEN's lower bound `10` is above its upper bound `1`, \
                 so this condition is never true",
            ),
            (
                "SELECT n FROM t WHERE m > 0 AND d BETWEEN '2024-12-31' AND '2024-01-01'",
                "d BETWEEN '2024-12-31' AND '2024-01-01'",
                "BETWEEN's lower bound `'2024-12-31'` is above its upper bound `'2024-01-01'`, \
                 so this condition is never true",
            ),
            (
                "DELETE FROM t WHERE m BETWEEN 5 + 5 AND 9.99",
                "m BETWEEN 5 + 5 AND 9.99",
                "BETWEEN's lower bound `5 + 5` is above its upper bound `9.99`, \
                 so this condition is never true",
            ),
            (
                "SELECT n FROM t WHERE c BETWEEN '10' AND '9' OR n = 1",
                "c BETWEEN '10' AND '9'",
                "BETWEEN's lower bound `'10'` is above its upper bound `'9'`, \
                 so this condition is never true",
            ),
            (
                "SELECT n FROM t WHERE $1 BETWEEN 10 AND 1",
                "$1 BETWEEN 10 AND 1",
                "BETWEEN's lower bound `10` is above its upper bound `1`, \
                 so this condition is never true",
            ),
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(&sql[findings[0].span.clone()], span, "{sql}");
            assert_eq!(findings[0].message, message, "{sql}");
            assert_eq!(
                findings[0].help.as_deref(),
                Some("swap the bounds, or write BETWEEN SYMMETRIC, which takes them in any order"),
                "{sql}"
            );
        }
        for sql in [
            // A volatile value is computed for each bound: both may hold.
            "SELECT n FROM t WHERE random() * 20 BETWEEN 15 AND 5",
            "SELECT n FROM t WHERE (random() * 20)::int BETWEEN 15 AND 5",
            "SELECT n FROM t WHERE n <+> 0 BETWEEN 15 AND 5",
            "SELECT n FROM t WHERE (SELECT max(n) + random() FROM t) BETWEEN 10 AND 1",
            "SELECT n FROM t WHERE n BETWEEN 1 AND 10",
            "SELECT n FROM t WHERE n BETWEEN 1 AND 1",
            "SELECT n FROM t WHERE n BETWEEN SYMMETRIC 10 AND 1",
            // TRUE of every value but NULL.
            "SELECT n FROM t WHERE n NOT BETWEEN 10 AND 1",
            "SELECT n FROM t WHERE n BETWEEN $1 AND 1",
            "SELECT n FROM t WHERE n BETWEEN n AND 1",
            // The same `real` / `double precision`.
            "SELECT n FROM t WHERE f BETWEEN 1.00000000000000000002 AND 1.00000000000000000001",
            // In the database's collation, whichever it is.
            "SELECT n FROM t WHERE s BETWEEN 'b' AND 'A'",
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
        // Nor is a value whose cast, written or implicit, or function in
        // attribute notation is volatile.
        let mut casts = PgCatalog::new().unwrap();
        casts
            .apply_sql(
                "CREATE TYPE e AS ENUM ('a', 'b');
             CREATE TABLE t (n int, x e);
             CREATE FUNCTION vf(t) RETURNS int LANGUAGE sql VOLATILE
                 AS 'SELECT (random() * 20)::int';",
            )
            .unwrap();
        for sql in [
            "SELECT n FROM t WHERE t.vf BETWEEN 15 AND 5",
            "SELECT n FROM t WHERE (t).vf BETWEEN 15 AND 5",
        ] {
            assert_eq!(lint_rule(&casts, sql, RULE).len(), 0, "{sql}");
        }
        let sql = "SELECT n FROM t WHERE t.n BETWEEN 15 AND 5";
        assert_eq!(lint_rule(&casts, sql, RULE).len(), 1);
        casts
            .apply_sql(
                "CREATE FUNCTION vc(e) RETURNS int LANGUAGE sql VOLATILE
                 AS 'SELECT (random() * 20)::int';
             CREATE CAST (e AS int) WITH FUNCTION vc(e) AS IMPLICIT;",
            )
            .unwrap();
        for sql in [
            "SELECT n FROM t WHERE x::int BETWEEN 15 AND 5",
            "SELECT n FROM t WHERE CAST(x AS int) BETWEEN 15 AND 5",
            "SELECT n FROM t WHERE abs(x) BETWEEN 15 AND 5",
        ] {
            assert_eq!(lint_rule(&casts, sql, RULE).len(), 0, "{sql}");
        }
        // A WHEN decided as a whole is unreachable_case_branch's.
        let sql = "SELECT CASE WHEN n BETWEEN 10 AND 1 THEN 1 ELSE 2 END FROM t";
        assert_eq!(lint_rule(&db, sql, RULE).len(), 0);
        assert_eq!(lint_rule(&db, sql, Rule::UnreachableCaseBranch).len(), 1);
    }

    #[test]
    fn a_condition_that_is_never_true_is_reported() {
        let db = catalog();
        for (sql, reported) in [
            ("SELECT id FROM users WHERE false", "WHERE false"),
            ("SELECT id FROM users WHERE 1 = 2", "WHERE 1 = 2"),
            ("SELECT id FROM users WHERE NULL", "WHERE NULL"),
            ("SELECT id FROM users WHERE name = 'x' AND 1 > 2", "1 > 2"),
            (
                "SELECT id FROM users WHERE id BETWEEN 1 AND 2 AND 1 > 2",
                "1 > 2",
            ),
            (
                "SELECT u.id FROM users u LEFT JOIN users v ON false",
                "ON false",
            ),
            // The next FROM item after a comma is no part of the ON.
            (
                "SELECT u.id FROM users u LEFT JOIN users v ON -1 = 0, posts p",
                "ON -1 = 0",
            ),
            (
                "SELECT u.id FROM users u LEFT JOIN users v ON v.id = u.id AND 1 = 2, \
                 LATERAL (SELECT 1 FROM posts) p",
                "1 = 2",
            ),
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(findings[0].message, "condition is never true", "{sql}");
            assert_eq!(&sql[findings[0].span.clone()], reported, "{sql}");
            assert!(findings[0].fix.is_empty(), "{sql}");
        }
    }

    /// A condition starting with parentheses its own operand closes is
    /// reported whole, not from the operand's first token (where the span
    /// was the `100` alone, and the lint oracle checked that instead).
    #[test]
    fn a_condition_opening_with_parentheses_is_reported_whole() {
        let db = catalog();
        for (sql, reported) in [
            (
                "SELECT id FROM users WHERE ((100)::integer)::integer >= 2",
                "WHERE ((100)::integer)::integer >= 2",
            ),
            (
                "SELECT id FROM users WHERE name = 'x' AND ((1)::integer)::integer > 2",
                "((1)::integer)::integer > 2",
            ),
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(&sql[findings[0].span.clone()], reported, "{sql}");
        }
    }

    /// The reason may say "always true" of an operand while the condition
    /// is never true: the lint oracle reads the conclusion (it took the
    /// condition for always true, and found it refuted).
    #[test]
    fn an_operand_always_true_makes_a_condition_never_true() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE f (id integer PRIMARY KEY, flag boolean);
             CREATE TABLE g (id integer PRIMARY KEY, f_id integer);",
        )
        .unwrap();
        let sql = "SELECT g.id FROM g LEFT JOIN f ON f.id = g.f_id \
                   WHERE (NULLIF(f.flag, false) = false OR g.id > 1)";
        let findings = lint_rule(&db, sql, RULE);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(
            &sql[findings[0].span.clone()],
            "NULLIF(f.flag, false) = false"
        );
        assert!(
            findings[0].message.ends_with(
                "is always true where this is evaluated, so this condition is never true"
            ),
            "{}",
            findings[0].message
        );
    }

    #[test]
    fn conditions_that_may_vary_are_not_reported() {
        let db = catalog();
        for sql in [
            "SELECT id FROM users WHERE id = 1",
            "SELECT id FROM users WHERE $1",
            "SELECT id FROM users WHERE $1 = 1",
            "SELECT id FROM users WHERE random() > 0.5",
            "SELECT id FROM users WHERE now() > '2020-01-01'",
            "SELECT id FROM users WHERE EXISTS (SELECT 1 FROM posts)",
            // The condition `JOIN LATERAL` needs.
            "SELECT u.id FROM users u LEFT JOIN LATERAL (SELECT 1 x) s ON true",
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
    }

    // ── What the analyzer's facts decide ──────────────────────────────────

    fn refined() -> PgCatalog {
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_sql(
                "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
                 CREATE DOMAIN pct AS int CHECK (VALUE BETWEEN 0 AND 100);
                 CREATE TABLE orders (
                    id bigint PRIMARY KEY,
                    status text NOT NULL,
                    kind text,
                    qty int NOT NULL CHECK (qty >= 0),
                    price numeric CHECK (price > 0),
                    feeling mood NOT NULL,
                    discount pct,
                    note text,
                    legacy text,
                    CONSTRAINT orders_status_check CHECK (status IN ('open', 'paid', 'void')),
                    CHECK (kind IN ('a', 'b'))
                 );
                 CREATE TABLE old (
                    id int PRIMARY KEY,
                    state text NOT NULL
                 );
                 ALTER TABLE old ADD CONSTRAINT old_state CHECK (state IN ('x', 'y')) NOT VALID;
                 CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', \
                    deterministic = false);
                 CREATE TABLE tags (
                    label text COLLATE ci NOT NULL CHECK (label IN ('a', 'b'))
                 );",
            )
            .unwrap();
        catalog
    }

    /// The single finding of `sql`, its reported text and message.
    fn one(db: &PgCatalog, sql: &str) -> (String, String) {
        let findings = lint_rule(db, sql, RULE);
        assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
        assert!(findings[0].fix.is_empty(), "{sql}");
        (
            sql[findings[0].span.clone()].to_owned(),
            findings[0].message.clone(),
        )
    }

    /// What decides the comparison is cited, not a CHECK of the table that
    /// says nothing of the column: an enum's labels are its type's.
    #[test]
    fn the_enum_deciding_a_comparison_is_cited() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TYPE mech AS ENUM ('oauth');
             CREATE TYPE two AS ENUM ('a', 'b');
             CREATE TABLE acc (
                 id int PRIMARY KEY,
                 fp text CHECK (fp ~ '^[0-9a-f]{16}$'),
                 m mech NOT NULL,
                 t two NOT NULL CHECK (t = 'a'),
                 n int CHECK (id > 0),
                 flag boolean NOT NULL CHECK (id > 0)
             );",
        )
        .unwrap();
        for (sql, message) in [
            (
                "SELECT id FROM acc WHERE m = 'oauth'",
                "`m` is always 'oauth' (enum \"mech\"), so this condition is always true",
            ),
            (
                "SELECT id FROM acc WHERE t = 'b'",
                "`t` is always 'a' (CHECK constraint \"acc_t_check\"), so this condition is \
                 never true",
            ),
        ] {
            let (_, got) = one(&db, sql);
            assert_eq!(got, message, "{sql}");
        }
        for sql in [
            "SELECT id FROM acc WHERE n > 3000000000",
            "SELECT id FROM acc WHERE flag IN (true, false)",
        ] {
            for finding in lint_rule(&db, sql, RULE) {
                assert!(!finding.message.contains("CHECK"), "{sql}: {finding:?}");
            }
        }
    }

    #[test]
    fn a_value_the_column_cannot_have_is_never_true() {
        let db = refined();
        for (sql, reported, message) in [
            (
                "SELECT id FROM orders WHERE status = 'opne'",
                "status = 'opne'",
                "`status` is always one of 'open', 'paid', 'void' (CHECK constraint \
                 \"orders_status_check\"), so this condition is never true",
            ),
            (
                "SELECT id FROM orders WHERE status IN ('closd', 'shipped')",
                "status IN ('closd', 'shipped')",
                "`status` is always one of 'open', 'paid', 'void' (CHECK constraint \
                 \"orders_status_check\"), so this condition is never true",
            ),
            (
                "SELECT id FROM orders WHERE qty < 0",
                "qty < 0",
                "`qty` is always at least 0 (CHECK constraint \"orders_qty_check\"), so this \
                 condition is never true",
            ),
            (
                "SELECT id FROM orders WHERE discount > 200",
                "discount > 200",
                "`discount` is always between 0 and 100 (domain \"pct\"), so this condition is \
                 never true",
            ),
            ("SELECT id FROM orders WHERE price <= 0", "price <= 0", ""),
            // Reversed operands.
            (
                "SELECT id FROM orders WHERE 'opne' = status",
                "'opne' = status",
                "",
            ),
            // In an OR: dead code.
            (
                "SELECT id FROM orders WHERE id = $1 OR kind = 'c'",
                "kind = 'c'",
                "",
            ),
            // An ON clause, a HAVING, a FILTER, an UPDATE.
            (
                "SELECT o.id FROM orders o JOIN orders p ON p.id = o.id AND p.kind = 'z'",
                "p.kind = 'z'",
                "",
            ),
            (
                "SELECT kind FROM orders GROUP BY kind HAVING kind = 'z'",
                "kind = 'z'",
                "",
            ),
            (
                "SELECT count(*) FILTER (WHERE status = 'x') FROM orders",
                "status = 'x'",
                "",
            ),
            (
                "UPDATE orders SET note = 'n' WHERE status = 'x'",
                "status = 'x'",
                "",
            ),
            // The parts of a CASE WHEN not decided as a whole.
            (
                "SELECT CASE WHEN id = $1 OR status = 'x' THEN 1 ELSE 2 END FROM orders",
                "status = 'x'",
                "",
            ),
        ] {
            let (text, msg) = one(&db, sql);
            assert_eq!(text, reported, "{sql}");
            assert!(
                msg.ends_with("so this condition is never true"),
                "{sql}: {msg}"
            );
            if !message.is_empty() {
                assert_eq!(msg, message, "{sql}");
            }
        }
    }

    /// A CHECK over a call tree — `char_length(message) BETWEEN 1 AND 72`
    /// — bounds the same expression a query writes: the same calls, over
    /// the same columns, resolved to the same routines. Its value is still
    /// NULL when a column it reads is (a CONSTRAINT's arm saying so may
    /// hold), so only `never true` is proven without the column's NOT NULL.
    #[test]
    fn checks_over_expressions_bound_their_values() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE v (
                id uuid PRIMARY KEY,
                message text CHECK (message IS NULL OR char_length(message) BETWEEN 1 AND 72)
             );
             CREATE TABLE w (
                id integer PRIMARY KEY,
                n numeric CHECK (abs(n) < 10)
             );
             CREATE TABLE nv (id integer PRIMARY KEY, message text);
             ALTER TABLE nv ADD CONSTRAINT nv_message CHECK (
                message IS NULL OR char_length(message) BETWEEN 1 AND 72) NOT VALID;
             CREATE FUNCTION slow(text) RETURNS integer LANGUAGE sql STABLE
                AS 'SELECT char_length($1)';
             CREATE TABLE sv (
                id integer PRIMARY KEY,
                message text CHECK (message IS NULL OR slow(message) BETWEEN 1 AND 72)
             );",
        )
        .unwrap();
        for (sql, reported, message) in [
            (
                "SELECT id FROM v WHERE char_length(message) > 72",
                "char_length(message) > 72",
                "`char_length(message)` is always between 1 and 72 where this is evaluated, so \
                 this condition is never true",
            ),
            // Qualified by the entry's alias, the form the query writes.
            (
                "SELECT id FROM v AS v WHERE char_length(v.message) > 72",
                "char_length(v.message) > 72",
                "",
            ),
            (
                "SELECT id FROM w WHERE abs(n) >= 10",
                "abs(n) >= 10",
                "`abs(n)` is always below 10 where this is evaluated, so this condition is never \
                 true",
            ),
        ] {
            let (text, msg) = one(&db, sql);
            assert_eq!(text, reported, "{sql}");
            if !message.is_empty() {
                assert_eq!(msg, message, "{sql}");
            }
        }
        // Always true only with `message` known non-NULL; otherwise the
        // comparison is NULL for a NULL message.
        for sql in [
            "SELECT id FROM v WHERE char_length(message) <= 100",
            "SELECT id FROM v WHERE char_length(message) > 50",
            // A NOT VALID constraint: old rows may break it.
            "SELECT id FROM nv WHERE char_length(message) > 72",
            // A STABLE routine: the query may run under other settings.
            "SELECT id FROM sv WHERE slow(message) > 72",
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
        let (text, msg) = one(
            &db,
            "SELECT id FROM v WHERE message IS NOT NULL AND char_length(message) <= 100",
        );
        assert_eq!(text, "char_length(message) <= 100");
        assert_eq!(
            msg,
            "`char_length(message)` is always between 1 and 72 where this is evaluated, so this \
             condition is always true"
        );
    }

    /// The CHECK's routine is the one the constraint resolved to: a later
    /// query resolving the name to another function (PG's search path puts
    /// a user's before `pg_catalog` only when it says so) proves nothing.
    #[test]
    fn a_shadowing_function_proves_nothing_of_the_checks_expression() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE FUNCTION public.char_length(text) RETURNS integer LANGUAGE sql IMMUTABLE
                AS 'SELECT 100';
             SET search_path = public, pg_catalog;
             CREATE TABLE v (
                id integer PRIMARY KEY,
                message text CHECK (message IS NULL OR char_length(message) BETWEEN 1 AND 72)
             );",
        )
        .unwrap();
        // The query reads with the application's session path, `pg_catalog`
        // first: its `char_length` is the built-in, not the one the CHECK
        // resolved to.
        for sql in [
            "SELECT id FROM v WHERE char_length(message) > 72",
            "SELECT id FROM v WHERE char_length(message) <= 100 AND message IS NOT NULL",
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
    }

    #[test]
    fn what_earlier_conditions_settle_is_reported() {
        let db = refined();
        for (sql, reported, value) in [
            (
                "SELECT id FROM orders WHERE note = 'a' AND note = 'b'",
                "note = 'b'",
                "never true",
            ),
            (
                "SELECT id FROM orders WHERE qty > 5 AND qty > 3",
                "qty > 3",
                "always true",
            ),
            (
                "SELECT id FROM orders WHERE id = $1 AND qty = qty",
                "qty = qty",
                "always true",
            ),
            (
                "SELECT id FROM orders WHERE status IN ('open', 'paid', 'void')",
                "status IN ('open', 'paid', 'void')",
                "always true",
            ),
            (
                "SELECT id FROM orders WHERE qty >= 0",
                "qty >= 0",
                "always true",
            ),
            (
                "SELECT id FROM orders WHERE qty <> qty",
                "qty <> qty",
                "never true",
            ),
            (
                "SELECT id FROM orders WHERE EXISTS (SELECT count(*) FROM orders o WHERE o.id = 1)",
                "EXISTS (SELECT count(*) FROM orders o WHERE o.id = 1)",
                "always true",
            ),
            (
                "SELECT id FROM orders WHERE NOT EXISTS (SELECT 1)",
                "EXISTS (SELECT 1)",
                "always true",
            ),
        ] {
            let (text, msg) = one(&db, sql);
            assert_eq!(text, reported, "{sql}");
            assert!(msg.ends_with(value), "{sql}: {msg}");
        }
        let (_, msg) = one(&db, "SELECT id FROM orders WHERE note = 'a' AND note = 'b'");
        assert_eq!(
            msg,
            "`note` is always 'a' where this is evaluated, so this condition is never true"
        );
    }

    /// A WHERE's top-level `OR` is read as the ways it can be TRUE: with a
    /// CHECK refuting one arm, what the other says holds — here that `x`
    /// is 3, which decides a later `HAVING` (read past WHERE).
    #[test]
    fn an_or_arm_a_check_refutes_settles_what_the_other_says() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql("CREATE TABLE t (id int PRIMARY KEY, x int CHECK (x > 0), a int);")
            .unwrap();
        let sql = "SELECT x FROM t WHERE (x < 0 AND a IS NOT NULL) OR x = 3 \
                   GROUP BY x HAVING x = 4";
        let findings = lint_rule(&db, sql, RULE);
        let having = findings
            .iter()
            .find(|f| &sql[f.span.clone()] == "x = 4")
            .unwrap_or_else(|| panic!("{sql}: {findings:?}"));
        assert_eq!(
            having.message,
            "`x` is always 3 where this is evaluated, so this condition is never true"
        );
        // The arm the CHECK leaves possible says nothing of `x`.
        let sql = "SELECT x FROM t WHERE (x > 5 AND a IS NOT NULL) OR x = 3 \
                   GROUP BY x HAVING x = 4";
        assert!(
            lint_rule(&db, sql, RULE)
                .iter()
                .all(|f| !f.message.contains("always 3")),
            "{sql}"
        );
    }

    /// A HAVING's top-level `OR` is read the same way where the select list
    /// is read: the CHECK refutes `b IS NULL`, so `b = 5` holds, which
    /// decides the select list's `b = 7`.
    #[test]
    fn an_or_in_a_having_settles_a_select_list_condition() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql("CREATE TABLE t (id int PRIMARY KEY, b int NOT NULL CHECK (b > 0), c int);")
            .unwrap();
        let sql = "SELECT CASE WHEN b = 7 OR c > 0 THEN 1 ELSE 2 END FROM t \
                   GROUP BY b, c HAVING (b IS NULL AND c IS NOT NULL) OR b = 5";
        let (text, msg) = one(&db, sql);
        assert_eq!(text, "b = 7", "{sql}");
        assert!(msg.ends_with("never true"), "{sql}: {msg}");
        assert!(
            msg.contains("`b` is always 5 where this is evaluated"),
            "{sql}: {msg}"
        );
    }

    #[test]
    fn what_may_vary_or_others_own_is_not_reported() {
        let db = refined();
        for sql in [
            "SELECT id FROM orders WHERE status = 'open'",
            "SELECT id FROM orders WHERE status IN ('open', 'paid')",
            "SELECT id FROM orders WHERE status = $1",
            "SELECT id FROM orders WHERE qty > 0",
            "SELECT id FROM orders WHERE qty < 5",
            "SELECT id FROM orders WHERE price > 1",
            "SELECT id FROM orders WHERE note = 'x'",
            // Nullable: TRUE or NULL is not always true.
            "SELECT id FROM orders WHERE kind IN ('a', 'b')",
            "SELECT id FROM orders WHERE price > 0",
            "SELECT id FROM orders WHERE note = note",
            // The earlier condition doesn't settle it.
            "SELECT id FROM orders WHERE qty > 3 AND qty > 5",
            "SELECT id FROM orders WHERE note = 'a' OR note = 'b'",
            // A NOT VALID constraint: old rows may hold any value.
            "SELECT id FROM old WHERE state = 'z'",
            // A nondeterministic collation: 'A' passes `IN ('a', 'b')`.
            "SELECT label FROM tags WHERE label = 'A'",
            // Others' findings.
            "SELECT id FROM orders WHERE status = NULL",
            "SELECT id FROM orders WHERE status IS NULL",
            "SELECT id FROM orders WHERE status IS NOT NULL",
            // An enum label the type has (all of them: the analyzer's
            // refinement of an enum).
            "SELECT id FROM orders WHERE feeling = 'ok'",
            // A subquery that may return no row.
            "SELECT id FROM orders WHERE EXISTS (SELECT 1 FROM orders o WHERE o.qty > 3)",
            "SELECT id FROM orders WHERE EXISTS (SELECT count(*) FROM orders HAVING count(*) > 1)",
            "SELECT id FROM orders WHERE EXISTS (SELECT generate_series(1, 0))",
            "SELECT id FROM orders WHERE EXISTS (SELECT 1 LIMIT $1)",
            // An outer query's aggregate.
            "SELECT o.id FROM orders o GROUP BY o.id \
             HAVING EXISTS (SELECT max(o.qty) FROM orders p WHERE p.id = 1)",
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
    }

    #[test]
    fn a_when_decided_as_a_whole_is_left_to_unreachable_case_branch() {
        let db = refined();
        for sql in [
            "SELECT CASE WHEN status = 'x' THEN 1 ELSE 2 END FROM orders",
            "SELECT CASE WHEN qty >= 0 THEN 1 ELSE 2 END FROM orders",
            "SELECT CASE WHEN id = $1 AND status = 'x' THEN 1 ELSE 2 END FROM orders",
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
            let branch = lint_rule(&db, sql, Rule::UnreachableCaseBranch);
            assert_eq!(branch.len(), 1, "{sql}: {branch:?}");
        }
    }

    #[test]
    fn messages_quote_named_parameters_as_written() {
        let db = refined();
        for (sql, message) in [
            (
                "SELECT id FROM orders WHERE abs($d::int) < 0",
                "`abs($d::int)` is always at least 0 where this is evaluated, so this condition \
                 is never true",
            ),
            // The whole operand, not its first token.
            (
                "SELECT id FROM orders WHERE CASE WHEN $f::bool THEN 1 ELSE 2 END = 3",
                "`CASE WHEN $f::bool THEN 1 ELSE 2 END` is always one of 1, 2 where this is \
                 evaluated, so this condition is never true",
            ),
            (
                "SELECT id FROM orders WHERE greatest(qty, $d::int) < 0",
                "`greatest(qty, $d::int)` is always at least 0 where this is evaluated, so this \
                 condition is never true",
            ),
        ] {
            let (_, msg) = one(&db, sql);
            assert_eq!(msg, message, "{sql}");
        }
    }
}
