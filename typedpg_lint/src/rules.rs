//! The lint rules. Both walk every node of the parse tree, so a site inside
//! a subquery, a CTE (data-modifying ones included), a CASE or a JOIN's ON
//! is visited like any other.

use typedpg_analyzer::{CastMethod, PgTypeOid, TypType};
use typedpg_core::{QualifiedName, quote_identifier};
use typedpg_pg_query::NodeRef;
use typedpg_pg_query::ast::{
    AExpr, AExprKind, BoolExprType, CaseWhen, Node, Node as N, RangeVar, SubLink, SubLinkType,
};

use crate::{Ctx, RawFinding, Rule};

mod boolean_comparison;
mod cartesian_join;
mod case_without_else;
mod check_violation;
mod comma_join;
mod constant_condition;
mod float_equality;
mod insert_without_columns;
mod integer_division;
mod left_join_nullified;
mod like_unescaped_param;
mod limit_without_order;
mod non_sargable_predicate;
#[cfg(feature = "pg_sanity")]
pub(crate) mod oracle;
mod ordinal_reference;
mod outer_reference_in_subquery;
mod redundant_alias;
mod redundant_cast;
mod redundant_count_argument;
mod redundant_distinct;
mod redundant_group_by;
mod redundant_join;
mod redundant_limit;
mod redundant_null_check;
mod redundant_order_by;
mod scalar_subquery_multiple_rows;
mod self_assignment;
mod simplifiable_case;
mod timestamp_timezone_mix;
mod unbounded_write;
mod unreachable_case_branch;
mod unstable_order;
mod unused_cte;

/// The operators `null_comparison` reports: the ordinary comparisons, not
/// `IS [NOT] DISTINCT FROM` or the pattern operators.
const COMPARISONS: &[&str] = &["=", "<>", "!=", "<", ">", "<=", ">="];

pub(crate) fn findings(rule: Rule, ctx: &Ctx<'_>) -> Vec<RawFinding> {
    match rule {
        Rule::NullComparison => null_comparison(ctx),
        Rule::UnboundedWrite => unbounded_write::findings(ctx),
        Rule::NotInNullable => not_in_nullable(ctx),
        Rule::RedundantNullCheck => redundant_null_check::findings(ctx),
        Rule::LimitWithoutOrder => limit_without_order::findings(ctx),
        Rule::RedundantLimit => redundant_limit::findings(ctx),
        Rule::RedundantDistinct => redundant_distinct::findings(ctx),
        Rule::ConstantCondition => constant_condition::findings(ctx),
        Rule::UnreachableCaseBranch => unreachable_case_branch::findings(ctx),
        Rule::CaseWithoutElse => case_without_else::findings(ctx),
        Rule::RedundantCast => redundant_cast::findings(ctx),
        Rule::RedundantAlias => redundant_alias::findings(ctx),
        Rule::OuterReferenceInSubquery => outer_reference_in_subquery::findings(ctx),
        Rule::CartesianJoin => cartesian_join::findings(ctx),
        Rule::InsertWithoutColumns => insert_without_columns::findings(ctx),
        Rule::SelfAssignment => self_assignment::findings(ctx),
        Rule::UnusedCte => unused_cte::findings(ctx),
        Rule::SimplifiableCase => simplifiable_case::findings(ctx),
        Rule::LikeUnescapedParam => like_unescaped_param::findings(ctx),
        Rule::RedundantJoin => redundant_join::findings(ctx),
        Rule::ScalarSubqueryMultipleRows => scalar_subquery_multiple_rows::findings(ctx),
        Rule::TimestampTimezoneMix => timestamp_timezone_mix::findings(ctx),
        Rule::IntegerDivision => integer_division::findings(ctx),
        Rule::LeftJoinNullified => left_join_nullified::findings(ctx),
        Rule::CheckViolation => check_violation::findings(ctx),
        Rule::UnstableOrder => unstable_order::findings(ctx),
        Rule::RedundantOrderBy => redundant_order_by::findings(ctx),
        Rule::RedundantGroupBy => redundant_group_by::findings(ctx),
        Rule::RedundantCountArgument => redundant_count_argument::findings(ctx),
        Rule::CommaJoin => comma_join::findings(ctx),
        Rule::OrdinalReference => ordinal_reference::findings(ctx),
        Rule::BooleanComparison => boolean_comparison::findings(ctx),
        Rule::NonSargablePredicate => non_sargable_predicate::findings(ctx),
        Rule::FloatEquality => float_equality::findings(ctx),
        // The migration and schema rules run over a migration's statements,
        // not over a query.
        Rule::CreateIndexBlocking
        | Rule::AddConstraintScan
        | Rule::SetNotNullScan
        | Rule::AlterTableRewrite
        | Rule::FkWithoutIndex
        | Rule::RedundantIndex
        | Rule::FkTypeMismatch
        | Rule::LockWithoutTimeout
        | Rule::DropIndexBlocking
        | Rule::RebuildBlocking
        | Rule::DetachPartitionBlocking
        | Rule::ValidateConstraintBlocking
        | Rule::AttachPartitionScan
        | Rule::UnvalidatedConstraint
        | Rule::TableWithoutPrimaryKey
        | Rule::PolicyWithoutRls
        | Rule::RlsWithoutPolicy
        | Rule::SecurityDefinerWithoutSearchPath
        | Rule::PreferTimestamptz
        | Rule::PreferIdentity
        | Rule::PreferText
        | Rule::PreferBigintPk
        | Rule::PreferJsonb
        // The binding and call-site rules run over the Rust source of the
        // invocation, in `typedpg_cli`, which alone sees it.
        | Rule::RedundantBinding
        | Rule::RenamingBinding
        | Rule::FetchOneMultipleRows
        | Rule::FetchAllSingleRow
        | Rule::UnusedReturning
        | Rule::JsonStringifyParam
        // It compares the deployed code's queries across two schemas, in
        // `deployed`.
        | Rule::DeployedQueryBreakage
        | Rule::InvalidAllow
        | Rule::InternalError => Vec::new(),
    }
}

// ── null_comparison ────────────────────────────────────────────────────────

fn null_comparison(ctx: &Ctx<'_>) -> Vec<RawFinding> {
    let mut out = Vec::new();
    for (node, _) in ctx.tree.nodes() {
        match node {
            NodeRef::AExpr(expr) => comparison(ctx, expr, &mut out),
            NodeRef::CaseWhen(when) => case_when(ctx, when, &mut out),
            _ => {}
        }
    }
    out
}

fn comparison(ctx: &Ctx<'_>, expr: &AExpr, out: &mut Vec<RawFinding>) {
    match expr.kind {
        AExprKind::AexprOp => {
            let Some(operator) = operator_name(expr) else {
                return;
            };
            // The operator the comparison resolved to, not every operator of
            // its name: a user-defined `=` CALLED ON NULL INPUT on some
            // other type says nothing of this one.
            if !COMPARISONS.contains(&operator) || !resolves_strict(ctx, expr.location) {
                return;
            }
            let left_null = expr
                .lexpr
                .as_ref()
                .is_some_and(|node| is_null_literal(ctx, node));
            let right_null = expr
                .rexpr
                .as_ref()
                .is_some_and(|node| is_null_literal(ctx, node));
            if !left_null && !right_null {
                return;
            }
            let start = expr
                .lexpr
                .as_ref()
                .and_then(operand_start)
                .or_else(|| location(expr.location))
                .unwrap_or(0);
            let end = expr
                .rexpr
                .as_ref()
                .map(|right| {
                    let right_start = operand_start(right).unwrap_or(start);
                    expression_end(ctx, right_start)
                })
                .filter(|end| *end > start)
                .unwrap_or(start + 4);
            out.push(RawFinding {
                span: start..end,
                message: "comparison with NULL is never true".to_owned(),
                help: Some("use IS NULL / IS NOT NULL".to_owned()),
                fix: Vec::new(),
            });
        }
        AExprKind::AexprIn if operator_name(expr) == Some("<>") => {
            // `NOT IN` compares with `<>` item by item; the `<>` it
            // resolved to may be a user-defined one that accepts NULL.
            if !resolves_strict(ctx, expr.location) {
                return;
            }
            let Some(right) = expr.rexpr.as_ref() else {
                return;
            };
            let N::List(list) = right else {
                return;
            };
            if !list
                .items
                .iter()
                .any(|node| node.as_ref().is_some_and(|node| is_null_literal(ctx, node)))
            {
                return;
            }
            let start = expr
                .lexpr
                .as_ref()
                .and_then(operand_start)
                .or_else(|| location(expr.location))
                .unwrap_or(0);
            let end = usize::try_from(expr.rexpr_list_end)
                .ok()
                .map(|end| end + 1)
                .filter(|end| *end > start)
                .unwrap_or_else(|| expression_end(ctx, start));
            out.push(RawFinding {
                span: start..end,
                message: "NOT IN with a NULL in the list is never true".to_owned(),
                help: Some("remove the NULL from the list".to_owned()),
                fix: Vec::new(),
            });
        }
        _ => {}
    }
}

fn case_when(ctx: &Ctx<'_>, when: &CaseWhen, out: &mut Vec<RawFinding>) {
    let Some(expr) = when.expr.as_ref() else {
        return;
    };
    // A simple CASE compares `test = value`, its operator recorded at the
    // WHEN.
    if !is_null_literal(ctx, expr) || !resolves_strict(ctx, when.location) {
        return;
    }
    let expr_start = operand_start(expr).unwrap_or(0);
    let end = if expr_start > 0 || location(when.location).is_some() {
        expression_end(ctx, expr_start)
    } else {
        expr_start + 4
    };
    let start = location(when.location)
        .filter(|start| *start <= expr_start)
        .unwrap_or(expr_start);
    out.push(RawFinding {
        span: start..end.max(expr_start + 4),
        message: "CASE ... WHEN NULL never matches".to_owned(),
        help: Some("use CASE WHEN x IS NULL".to_owned()),
        fix: Vec::new(),
    });
}

/// Whether every operator resolved at `location` is strict, a NULL operand
/// making its result NULL. Unknown (the site was never analyzed) is not.
fn resolves_strict(ctx: &Ctx<'_>, location: i32) -> bool {
    ctx.view.operator_is_strict(location) == Some(true)
}

/// The operator's name without its schema: `OPERATOR(pg_catalog.=)` is
/// `=`.
pub(super) fn operator_name(expr: &AExpr) -> Option<&str> {
    expr.name.iter().rev().find_map(|node| match node {
        Some(N::String(s)) => Some(s.sval.as_str()),
        _ => None,
    })
}

/// Whether `node` is a NULL literal under casts that keep it NULL.
///
/// A cast can turn NULL into a value: a cast function `CALLED ON NULL INPUT`
/// (`proisstrict = false`) may return anything. Only a binary / I/O cast, a
/// strict cast function, or a cast the parser resolves without a function
/// (the `unknown` NULL literal itself, or a built-in I/O conversion) is
/// known to leave NULL NULL; anything whose path cannot be resolved is not
/// treated as a NULL literal.
pub(super) fn is_null_literal(ctx: &Ctx<'_>, node: &Node) -> bool {
    match node {
        N::AConst(value) => value.isnull,
        N::TypeCast(cast) => {
            let Some(arg) = cast.arg.as_ref() else {
                return false;
            };
            if !is_null_literal(ctx, arg) {
                return false;
            }
            let Some(target) = cast
                .type_name
                .as_ref()
                .and_then(|name| ctx.catalog.lint_resolve_type_name(name))
            else {
                return false;
            };
            let source = match arg {
                // A bare NULL literal is `unknown`: the parser makes a NULL
                // constant of the target type directly, with no function.
                N::AConst(_) => None,
                N::TypeCast(inner) => inner
                    .type_name
                    .as_ref()
                    .and_then(|name| ctx.catalog.lint_resolve_type_name(name)),
                _ => return false,
            };
            cast_preserves_null(ctx, source, target)
        }
        _ => false,
    }
}

/// Whether casting a NULL of type `source` (unknown for a bare NULL literal)
/// to `target` yields NULL.
fn cast_preserves_null(ctx: &Ctx<'_>, source: Option<PgTypeOid>, target: PgTypeOid) -> bool {
    let catalog = ctx.catalog;
    let Some(target_type) = catalog.type_row(target) else {
        return false;
    };
    // A domain's NOT NULL / CHECK constraints run on the cast's result and
    // can reject a NULL; the catalog does not expose every check here, so
    // never treat a domain cast as a plain NULL literal.
    if target_type.typtype == TypType::Domain {
        return false;
    }
    let Some(source) = source else {
        // `NULL` written as a literal is `unknown`: the parser makes it a
        // NULL constant of the target type, without calling a function.
        return true;
    };
    if source == target {
        return true;
    }
    if let Some(cast) = catalog
        .iter_casts()
        .find(|cast| cast.castsource == source && cast.casttarget == target)
    {
        return match cast.castmethod {
            CastMethod::Binary | CastMethod::InOut => true,
            CastMethod::Function => cast.castfunc.is_some_and(|function| {
                catalog
                    .pg_proc()
                    .get(&function)
                    .is_some_and(|proc| proc.proisstrict)
            }),
        };
    }
    // No pg_cast row: PostgreSQL may still resolve the cast through the
    // types' I/O functions, which keep NULL. Trust that only between
    // built-in types, where no user-defined input/output function is
    // involved.
    is_builtin_type(ctx, source) && is_builtin_type(ctx, target)
}

fn is_builtin_type(ctx: &Ctx<'_>, oid: PgTypeOid) -> bool {
    ctx.catalog
        .type_row(oid)
        .and_then(|ty| ctx.catalog.namespace_name(ty.typnamespace))
        == Some("pg_catalog")
}

/// The start of the token sequence of `node`, descending through casts so
/// `NULL::int` starts at `NULL` (a `TypeCast`'s own location is its `::`).
pub(super) fn operand_start(node: &Node) -> Option<usize> {
    match node {
        N::AConst(value) if value.isnull => location(value.location),
        N::TypeCast(cast) => cast
            .arg
            .as_ref()
            .and_then(operand_start)
            .or_else(|| node_start(node)),
        _ => node_start(node),
    }
}

pub(super) fn node_start(node: &Node) -> Option<usize> {
    typedpg_pg_query::NodeRef::location(node.to_ref())
        .and_then(|location| usize::try_from(location).ok())
}

pub(super) fn location(location: i32) -> Option<usize> {
    usize::try_from(location).ok()
}

/// The end of the expression starting at `start`, scanning tokens until a
/// token that can't be part of it at paren depth zero.
pub(super) fn expression_end(ctx: &Ctx<'_>, start: usize) -> usize {
    let mut depth = 0usize;
    let mut seen = false;
    let mut end = start;
    for token in ctx.tokens.iter().filter(|token| token.start >= start) {
        let text = &ctx.sql[token.start..token.end];
        if text == ")" {
            if depth == 0 {
                break;
            }
            depth -= 1;
        } else if seen && depth == 0 && is_terminator(text) {
            break;
        } else if text == "(" {
            depth += 1;
        }
        seen = true;
        end = token.end;
    }
    end
}

/// The start of `node`'s first token: an operator expression starts at its
/// left operand (`A_Expr`'s own location is its operator), a boolean
/// expression at its first argument, a cast or test at its operand.
pub(super) fn leftmost_start(node: &Node) -> Option<usize> {
    match node {
        N::AExpr(expr) => expr
            .lexpr
            .as_ref()
            .and_then(leftmost_start)
            .or_else(|| location(expr.location)),
        N::BoolExpr(expr) if expr.boolop != BoolExprType::NotExpr => expr
            .args
            .first()
            .and_then(Option::as_ref)
            .and_then(leftmost_start)
            .or_else(|| location(expr.location)),
        N::TypeCast(cast) => cast
            .arg
            .as_ref()
            .and_then(leftmost_start)
            .or_else(|| node_start(node)),
        N::NullTest(test) => test
            .arg
            .as_ref()
            .and_then(leftmost_start)
            .or_else(|| location(test.location)),
        N::BooleanTest(test) => test
            .arg
            .as_ref()
            .and_then(leftmost_start)
            .or_else(|| location(test.location)),
        _ => node_start(node),
    }
}

/// The bytes `node` covers: from the first to the last token its subtree
/// has a location for, widened so the parentheses, brackets and `CASE …
/// END` opened or closed in between are balanced (`f(x)` ends at its `)`,
/// the `(a + b) * 2` of a product starts at its `(`). A trailing keyword no
/// node locates (`IS NULL`'s `NULL`) is not included.
pub(super) fn node_span(ctx: &Ctx<'_>, node: NodeRef<'_>) -> Option<std::ops::Range<usize>> {
    let mut first: Option<usize> = None;
    let mut last: Option<usize> = None;
    let mut stack = vec![node];
    while let Some(inner) = stack.pop() {
        if let Some(at) = inner.location().and_then(|at| usize::try_from(at).ok()) {
            first = Some(first.map_or(at, |first| first.min(at)));
            last = Some(last.map_or(at, |last| last.max(at)));
        }
        stack.extend(inner.children());
    }
    let (first, last) = (first?, last?);
    let opens = |text: &str| text == "(" || text == "[" || text.eq_ignore_ascii_case("CASE");
    let closes = |text: &str| text == ")" || text == "]" || text.eq_ignore_ascii_case("END");
    let start_index = ctx.tokens.iter().position(|token| token.start >= first)?;
    let mut depth = 0isize;
    let mut lowest = 0isize;
    let mut end = first;
    let mut index = start_index;
    while let Some(token) = ctx.tokens.get(index) {
        let text = &ctx.sql[token.start..token.end];
        if token.start > last && depth <= lowest {
            // A name no node locates past the last one: the rest of a
            // qualified function name, a call's parenthesized arguments
            // (`count(*)`'s star has no location).
            if text == "." && index + 1 < ctx.tokens.len() {
                end = ctx.tokens[index + 1].end;
                index += 2;
                continue;
            }
            if text != "(" {
                break;
            }
        }
        if opens(text) {
            depth += 1;
        } else if closes(text) {
            depth -= 1;
            lowest = lowest.min(depth);
        }
        end = token.end;
        index += 1;
    }
    // Parentheses closed after `first` that opened before it.
    let mut start = first;
    let mut missing = -lowest;
    let mut index = start_index;
    while missing > 0 && index > 0 {
        index -= 1;
        let token = ctx.tokens[index];
        let text = &ctx.sql[token.start..token.end];
        if closes(text) {
            missing += 1;
        } else if opens(text) {
            missing -= 1;
        }
        start = token.start;
    }
    Some(start..end.max(start))
}

/// Scan the tokens starting at byte `from`, keeping track of parentheses,
/// brackets and `CASE … END`: stop at the first token at nesting depth zero
/// that `stop` accepts, or that closes a level opened before `from`.
/// Returns the end of the last token before it (`from` when none) and its
/// index in [`Ctx::tokens`] (`None` at the end of the text).
pub(super) fn scan_until(
    ctx: &Ctx<'_>,
    from: usize,
    mut stop: impl FnMut(&str) -> bool,
) -> (usize, Option<usize>) {
    let mut depth = 0usize;
    let mut end = from;
    for (index, token) in ctx.tokens.iter().enumerate() {
        if token.start < from {
            continue;
        }
        let text = &ctx.sql[token.start..token.end];
        let opens = text == "(" || text == "[" || text.eq_ignore_ascii_case("CASE");
        let closes = text == ")" || text == "]" || text.eq_ignore_ascii_case("END");
        if depth == 0 && (closes || stop(text)) {
            return (end, Some(index));
        }
        if opens {
            depth += 1;
        } else if closes {
            depth -= 1;
        }
        end = token.end;
    }
    (end, None)
}

/// Whether `text` is a keyword that starts a clause after a select list, a
/// condition or a `RETURNING` list.
/// The start of expression `node` as written: its first token, or the
/// parenthesis before it that a part of it closes (`((x)::int)::int > 2`
/// starts at the first `(`, where [`leftmost_start`] gives `x`).
pub(super) fn expression_start(ctx: &Ctx<'_>, node: &Node) -> Option<usize> {
    let start = leftmost_start(node)?;
    Some(node_span(ctx, node.to_ref()).map_or(start, |span| span.start.min(start)))
}

/// The span of boolean expression `node`: from its first token to the
/// clause keyword or closing parenthesis that ends it — or, unless
/// `whole`, to the `AND` (outside a `BETWEEN … AND`) or `OR` after it at
/// its own depth, when it is an argument of one (an `OR` itself only ends
/// at an `AND`).
pub(super) fn condition_span(
    ctx: &Ctx<'_>,
    node: &Node,
    whole: bool,
) -> Option<std::ops::Range<usize>> {
    let start = expression_start(ctx, node)?;
    let or = matches!(node, N::BoolExpr(b) if b.boolop == BoolExprType::OrExpr);
    let mut between = false;
    let stop = |text: &str| {
        if text.eq_ignore_ascii_case("BETWEEN") {
            between = true;
            return false;
        }
        if text.eq_ignore_ascii_case("AND") && between {
            between = false;
            return false;
        }
        ends_condition(text)
            || (!whole
                && (text.eq_ignore_ascii_case("AND") || (!or && text.eq_ignore_ascii_case("OR"))))
    };
    let (end, _) = scan_until(ctx, start, but_distinct_from(stop));
    Some(start..end.max(start + 1))
}

/// The spans of the items of an `ORDER BY` or `GROUP BY` list, given each
/// item's expression node: from its first token to the `,` after it, or
/// to the clause or parenthesis that ends the list (the last item), so an
/// item's `ASC` / `DESC`, `NULLS …` and `USING` are its own.
pub(super) fn clause_item_spans(
    ctx: &Ctx<'_>,
    items: &[Option<&Node>],
) -> Option<Vec<std::ops::Range<usize>>> {
    items
        .iter()
        .map(|item| {
            // An item wrapped whole in parentheses, `(id)`, is a list item
            // with them.
            let start = wrapping_parens(ctx, node_span(ctx, (*item)?.to_ref())?).start;
            let (end, _) = scan_until(ctx, start, |text| {
                text == "," || (starts_clause(text) && !text.eq_ignore_ascii_case("USING"))
            });
            Some(start..end.max(start + 1))
        })
        .collect()
}

/// The expressions that name an output column without an alias
/// (`FigureColname`): a select list or `RETURNING` item's expression, and
/// what it takes its name from — a cast's or `COLLATE`'s operand, a
/// `CASE`'s `ELSE`. Rewriting one of them may rename the column.
pub(super) fn naming_expressions<'a>(ctx: &'a Ctx<'_>) -> Vec<&'a Node> {
    let mut out = Vec::new();
    for (node, _) in ctx.tree.nodes() {
        if let NodeRef::ResTarget(target) = node
            && target.name.is_empty()
        {
            let mut value = target.val.as_ref();
            while let Some(node) = value {
                out.push(node);
                value = match node {
                    N::TypeCast(cast) => cast.arg.as_ref(),
                    N::CollateClause(collate) => collate.arg.as_ref(),
                    N::CaseExpr(case) => case.defresult.as_ref(),
                    _ => None,
                };
            }
        }
    }
    out
}

/// `span` widened over the parentheses wrapping it whole: `(x)` and `((x))`
/// for `x`. Only for a span no call or other syntax can enclose in
/// parentheses of its own (a list item of a clause, a `WHEN` condition).
pub(super) fn wrapping_parens(
    ctx: &Ctx<'_>,
    span: std::ops::Range<usize>,
) -> std::ops::Range<usize> {
    let mut span = span;
    loop {
        let before = ctx.tokens.iter().rfind(|token| token.end <= span.start);
        let after = ctx.tokens.iter().find(|token| token.start >= span.end);
        match (before, after) {
            (Some(open), Some(close))
                if &ctx.sql[open.start..open.end] == "("
                    && &ctx.sql[close.start..close.end] == ")" =>
            {
                span = open.start..close.end;
            }
            _ => return span,
        }
    }
}

/// The edit removing item `index` of a comma-separated list whose items
/// span `spans`, when `removed` (sorted) are the items going and some item
/// stays: from the end of the item before it when one before it stays
/// (`a, b` → `a`), else up to the start of the next one (`a, b` → `b`).
/// Each item's edit is valid alone and together with the others.
pub(super) fn list_item_removal(
    spans: &[std::ops::Range<usize>],
    removed: &[usize],
    index: usize,
) -> Option<std::ops::Range<usize>> {
    if (0..index).any(|before| !removed.contains(&before)) {
        Some(spans[index - 1].end..spans[index].end)
    } else {
        Some(spans[index].start..spans.get(index + 1)?.start)
    }
}

pub(super) fn starts_clause(text: &str) -> bool {
    [
        "FROM",
        "INTO",
        "WHERE",
        "GROUP",
        "HAVING",
        "WINDOW",
        "ORDER",
        "LIMIT",
        "OFFSET",
        "FETCH",
        "FOR",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "RETURNING",
        "ON",
        "USING",
        "JOIN",
        "INNER",
        "LEFT",
        "RIGHT",
        "FULL",
        "CROSS",
        "NATURAL",
        "WHEN",
        "THEN",
    ]
    .iter()
    .any(|keyword| text.eq_ignore_ascii_case(keyword))
        || text == ";"
}

/// `stop`, not asked of the `FROM` of an `IS [NOT] DISTINCT FROM`, which
/// starts no clause.
pub(super) fn but_distinct_from(mut stop: impl FnMut(&str) -> bool) -> impl FnMut(&str) -> bool {
    let mut distinct = false;
    move |text| {
        let after_distinct =
            std::mem::replace(&mut distinct, text.eq_ignore_ascii_case("DISTINCT"));
        !(after_distinct && text.eq_ignore_ascii_case("FROM")) && stop(text)
    }
}

/// Whether a token at a condition's own depth ends it: a clause keyword,
/// or a comma — no condition holds one outside parentheses, and a join's
/// `ON` may be followed by the next FROM item (`… ON a.x = 1, LATERAL …`).
pub(super) fn ends_condition(text: &str) -> bool {
    starts_clause(text) || text == ","
}

pub(super) fn is_terminator(text: &str) -> bool {
    if matches!(
        text,
        "," | ";"
            | "="
            | "<>"
            | "!="
            | "<"
            | ">"
            | "<="
            | ">="
            | "+"
            | "-"
            | "*"
            | "/"
            | "%"
            | "||"
    ) {
        return true;
    }
    [
        "AND",
        "OR",
        "THEN",
        "ELSE",
        "END",
        "WHEN",
        "FROM",
        "WHERE",
        "GROUP",
        "ORDER",
        "HAVING",
        "LIMIT",
        "OFFSET",
        "JOIN",
        "INNER",
        "LEFT",
        "RIGHT",
        "FULL",
        "CROSS",
        "NATURAL",
        "ON",
        "USING",
        "RETURNING",
        "SET",
        "VALUES",
        "INTO",
        "AS",
        "IS",
        "BETWEEN",
        "IN",
        "LIKE",
        "ILIKE",
        "SIMILAR",
        "COLLATE",
        "FILTER",
        "OVER",
        "WINDOW",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "FOR",
        "FETCH",
    ]
    .iter()
    .any(|keyword| text.eq_ignore_ascii_case(keyword))
}

// ── not_in_nullable ────────────────────────────────────────────────────────

fn not_in_nullable(ctx: &Ctx<'_>) -> Vec<RawFinding> {
    // The sublinks a `NOT` applies to directly: `x NOT IN (SELECT …)` is
    // `NOT (x = ANY (SELECT …))`.
    let negated: std::collections::HashSet<i32> = ctx
        .tree
        .nodes()
        .filter_map(|(node, _)| match node {
            NodeRef::BoolExpr(expr) if expr.boolop == BoolExprType::NotExpr => {
                match expr.args.as_slice() {
                    [Some(N::SubLink(sub))] => Some(sub.location),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect();
    let mut out = Vec::new();
    for (node, _) in ctx.tree.nodes() {
        let NodeRef::SubLink(sub) = node else {
            continue;
        };
        not_in(ctx, sub, negated.contains(&sub.location), &mut out);
    }
    out
}

/// `x NOT IN (SELECT …)` (a negated `x = ANY (SELECT …)`) and `x <> ALL
/// (SELECT …)` — the same comparison, `x <> y1 AND x <> y2 AND …` — with
/// a NULL on either side.
fn not_in(ctx: &Ctx<'_>, sub: &SubLink, negated: bool, out: &mut Vec<RawFinding>) {
    let operator = sub
        .oper_name
        .iter()
        .filter_map(|node| match node {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(".");
    let form = match sub.sub_link_type {
        SubLinkType::AnySublink if negated && (operator.is_empty() || operator == "=") => {
            "NOT IN (SELECT …)"
        }
        // A negated `<> ALL` may be TRUE (`NOT NULL` is NULL, but `NOT
        // FALSE` is TRUE): only the plain form keeps no rows.
        SubLinkType::AllSublink if !negated && operator == "<>" => "<> ALL (SELECT …)",
        _ => return,
    };
    // A row-valued `(a, b) NOT IN (SELECT …)` compares field by field, and
    // one NULL output column only makes the fields it is compared with
    // unknown: `(1, 2) NOT IN (SELECT 2, NULL)` still returns the row
    // because its first fields differ. The scalar null rule does not apply.
    if sub
        .testexpr
        .as_ref()
        .is_some_and(|node| matches!(node, N::RowExpr(_)))
    {
        return;
    }
    // The analyzer's facts: without one, we don't know either side's
    // nullability, and never guess. A comparison that is not strict (a
    // user-defined operator CALLED ON NULL INPUT) may decide a NULL.
    let Some(fact) = ctx.view.sublink_nullability(sub.location) else {
        return;
    };
    if !fact.operators_strict {
        return;
    }
    let message = match (fact.lhs_nullable, fact.subquery_nullable) {
        // A NULL left side against an empty subquery returns the row: the
        // "no rows" claim only holds once the subquery returns one.
        (true, true) => format!(
            "{form} returns no rows for a NULL left side when the subquery returns any row, \
             or when the subquery returns a NULL"
        ),
        (true, false) => {
            format!("{form} returns no rows for a NULL left side when the subquery returns any row")
        }
        (false, true) => format!("{form} returns no rows when the subquery returns a NULL"),
        (false, false) => return,
    };
    let start = sub
        .testexpr
        .as_ref()
        .and_then(operand_start)
        .or_else(|| location(sub.location))
        .unwrap_or(0);
    // Scan from the subquery's opening parenthesis: the `NOT` and `IN`
    // (or the operator) before it are terminators when scanning the left
    // expression.
    let sub_start = location(sub.location).unwrap_or(start);
    let end = ctx
        .tokens
        .iter()
        .filter(|token| token.start >= sub_start)
        .find(|token| &ctx.sql[token.start..token.end] == "(")
        .map(|token| expression_end(ctx, token.start))
        .unwrap_or_else(|| expression_end(ctx, start));
    out.push(RawFinding {
        span: start..end.max(start + 1),
        message,
        help: Some(
            "use NOT EXISTS (SELECT 1 FROM … WHERE …), or make both sides NOT NULL".to_owned(),
        ),
        fix: Vec::new(),
    });
}

pub(super) fn relation_end(ctx: &Ctx<'_>, relation: &RangeVar) -> Option<usize> {
    let start = location(relation.location)?;
    let mut tokens = ctx.tokens.iter().filter(|token| token.start >= start);
    let first = tokens.next()?;
    if relation.schemaname.is_empty() {
        return Some(first.end);
    }
    let mut seen_dot = false;
    for token in tokens {
        let text = &ctx.sql[token.start..token.end];
        if seen_dot {
            return Some(token.end);
        }
        if text == "." {
            seen_dot = true;
        }
    }
    Some(first.end)
}

/// Whether `relation` is `ONLY` a partitioned table, as the analyzer
/// resolved it: its parent has no storage, so the reference reads and
/// writes no row at all.
pub(super) fn only_partitioned(ctx: &Ctx<'_>, relation: &RangeVar) -> bool {
    !relation.inh
        && matches!(
            ctx.view.relation_of(relation),
            Some(typedpg_analyzer::RelationRef::Relation(oid))
                if ctx
                    .catalog
                    .class_row(oid)
                    .is_some_and(|class| class.relkind == typedpg_analyzer::RelKind::Partitioned)
        )
}

/// The table as the message names it, as SQL writes it: `users`,
/// `public.users`, `"My Users"`.
pub(crate) fn table_name(relation: &RangeVar) -> String {
    if relation.schemaname.is_empty() {
        quote_identifier(&relation.relname)
    } else {
        QualifiedName::new(relation.schemaname.clone(), relation.relname.clone()).to_string()
    }
}

/// What the rules' own tests share.
#[cfg(test)]
pub(crate) mod test_support {
    use typedpg_analyzer::PgCatalog;

    use crate::{Finding, LintOptions, Rule, SqlEdit, lint_query};

    /// A small schema: `users` and `posts`.
    pub(crate) fn catalog() -> PgCatalog {
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_sql(
                "CREATE TABLE users (
                    id bigint PRIMARY KEY,
                    name text,
                    email varchar(100) NOT NULL UNIQUE,
                    code char(3)
                 );
                 CREATE TABLE posts (
                    id bigint PRIMARY KEY,
                    user_id bigint NOT NULL REFERENCES users,
                    title text NOT NULL
                 );",
            )
            .unwrap();
        catalog
    }

    /// The findings of `rule` alone (every rule at its default level).
    pub(crate) fn lint_rule(catalog: &PgCatalog, sql: &str, rule: Rule) -> Vec<Finding> {
        lint_query(catalog, sql, &LintOptions::default())
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
            .into_iter()
            .filter(|finding| finding.rule == rule)
            .collect()
    }

    /// `sql` with every finding's fix applied, in the original text.
    pub(crate) fn fixed(sql: &str, findings: &[Finding]) -> String {
        let mut edits: Vec<SqlEdit> = findings
            .iter()
            .flat_map(|finding| finding.fix.clone())
            .collect();
        edits.sort_by_key(|edit| edit.range.start);
        let mut out = String::with_capacity(sql.len());
        let mut last = 0;
        for edit in edits {
            out.push_str(&sql[last..edit.range.start]);
            out.push_str(&edit.text);
            last = edit.range.end;
        }
        out.push_str(&sql[last..]);
        out
    }
}
