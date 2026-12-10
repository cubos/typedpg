use super::*;
use typedpg_pg_query::ast;

// ──────────────────────────────────────────────────────────────────────────────
// Bool expressions (AND, OR, NOT) — PG uses COERCION_ASSIGNMENT for args
// ──────────────────────────────────────────────────────────────────────────────

pub(crate) fn infer_bool_expr(
    expr: &ast::BoolExpr,
    ctx: Ctx<'_>,
    params: &mut ParamCollector,
) -> Result<ExprType, AnalyzeError> {
    // PG names the failing argument after the operator (`argument of NOT
    // must be type boolean, not type X`, likewise AND / OR) — the shared
    // clause walker owns the wording.
    let kind = match expr.boolop {
        ast::BoolExprType::NotExpr => crate::clause::ClauseKind::Not,
        ast::BoolExprType::OrExpr => crate::clause::ClauseKind::Or,
        _ => crate::clause::ClauseKind::And,
    };
    // Three-valued logic: `a OR b` is NULL only when neither arm is TRUE
    // and one is NULL. So each arm is read knowing the arms before it are
    // not TRUE (for AND: not FALSE) — `b IS NULL OR b > 0` never is NULL —
    // and a constant `true` arm of an OR (`false` of an AND) decides it.
    // (If the result were NULL, no arm would decide it, so every arm
    // would be read under facts that hold, hence be non-NULL: a
    // contradiction.)
    let op = expr.boolop;
    let or = op == ast::BoolExprType::OrExpr;
    let and_or = or || op == ast::BoolExprType::AndExpr;
    let own_log = crate::nonnull::StrictLog::default();
    let (ctx, log) = match ctx.strict_log {
        Some(log) => (ctx, log),
        None => (ctx.logging_strictness(&own_log), &own_log),
    };
    let own = crate::nonnull::own_aliases(ctx.scope);
    let mut before = crate::nonnull::Facts::default();
    let mut any_nullable = false;
    let mut decided = false;
    // Folding stops at an argument that decides the AND / OR: the planner
    // never reaches the ones after it. Past an argument that may fold to
    // one — a column of a pulled-up subquery, an inlined function, ... (see
    // `foldable`) — nothing is certainly folded either.
    // A literal FALSE argument of an AND (TRUE of an OR) reduces the whole
    // expression to it, dropping every other argument — so their relations
    // and functions are never checked.
    let literal_decided = and_or
        && expr.args.iter().any(|a| {
            super::plan_fold::certainly(a.as_ref(), ctx.snapshot)
                == super::plan_fold::Certain::Bool(or)
        });
    let mut dead = false;
    for arg in &expr.args {
        let narrowed = if and_or {
            ctx.null_ctx
                .with_local_facts(before.clone().restricted_to(&own))
        } else {
            None
        };
        let arg_ctx = match &narrowed {
            Some(n) => ctx.with_null_ctx(n),
            None => ctx,
        };
        let arg_dead = dead && !(!or && and_or && super::joined_before_folding(arg.as_ref(), ctx));
        let dropped = literal_decided
            && super::plan_fold::certainly(arg.as_ref(), ctx.snapshot)
                != super::plan_fold::Certain::Bool(or);
        let t = super::plan_fold::unless_dropped(dropped, || {
            super::plan_fold::unless_dead(arg_dead, || {
                crate::clause::coerce_clause_expr(arg.as_ref(), arg_ctx, params, kind)
            })
        })?;
        if and_or {
            let folded = super::plan_fold::fold(arg.as_ref(), ctx.snapshot);
            dead = dead
                || super::plan_fold::stops_after(folded, or)
                || (!folded.known() && super::foldable::foldable(arg.as_ref(), ctx).value);
        }
        any_nullable = any_nullable || t.nullable;
        if and_or {
            decided |= matches!(
                arg.as_ref(),
                Some(ast::Node::AConst(c)) if matches!(
                    &**c,
                    ast::AConst {
                        isnull: false,
                        val: Some(ast::AConstValue::Boolean(b)),
                        ..
                    } if b.boolval == or
                )
            );
            let facts = if or {
                crate::nonnull::nonnullable_unless_true(arg.as_ref(), ctx.scope, log, ctx.snapshot)
            } else {
                crate::nonnull::nonnullable_unless_false(arg.as_ref(), ctx.scope, log, ctx.snapshot)
            };
            before = before.union(facts);
        }
    }
    Ok(ExprType::scalar(oid::BOOL, any_nullable && !decided))
}

// ──────────────────────────────────────────────────────────────────────────────
// Common-type helpers shared by CASE / COALESCE / GREATEST / ARRAY
// ──────────────────────────────────────────────────────────────────────────────

/// PG's `select_common_type` for construct `label` (`CASE`, `COALESCE`, …)
/// followed by the `coerce_to_common_type` failure it implies, with PG's
/// wording for both: `CASE types A and B cannot be matched` (the running
/// candidate and the first input of another category, base types) and
/// `CASE/WHEN could not convert type A to B` (`CASE/ELSE` for the ELSE
/// result). All-unknown inputs resolve to text.
///
/// `nodes` are the inputs' expressions, parallel to `types`: the error
/// points at the one whose type failed, as PG does.
pub(crate) fn select_common_type(
    label: &str,
    types: &[PgTypeOid],
    nodes: &[Option<&ast::Node>],
    snapshot: &PgCatalog,
) -> Result<PgTypeOid, AnalyzeError> {
    let name = |t: PgTypeOid| crate::ddl::util::format_type_for_message(snapshot, t);
    coerce::select_common_type(types, snapshot).map_err(|e| match e {
        coerce::CommonTypeError::Mismatch(a, b) => {
            let span = failing_input_span(types, nodes, b, snapshot);
            let (a, b) = (name(a), name(b));
            let what = if matches!(label, "GREATEST" | "LEAST") {
                "arguments"
            } else {
                "branches"
            };
            crate::pgmsg::types_cannot_be_matched(
                label,
                &a,
                &b,
                "",
                Some(format!(
                    "add an explicit cast so the {what} share a type, e.g. `expr::{b}`"
                )),
                span,
            )
            .finalize_implicit()
        }
        coerce::CommonTypeError::CannotConvert { from, to } => {
            let span = failing_input_span(types, nodes, from, snapshot);
            // transformCaseExpr coerces the ELSE result (input 0) as
            // `CASE/ELSE` and each THEN result as `CASE/WHEN`.
            let context = match label {
                "CASE" if failing_input(types, from, snapshot) == Some(0) => "CASE/ELSE",
                "CASE" => "CASE/WHEN",
                other => other,
            };
            crate::pgmsg::could_not_convert_type(context, &name(from), &name(to), span)
                .finalize_implicit()
        }
    })
}

/// Where a common-type failure on (base) type `failing` is: the first
/// input of that type — `nodes` parallel to `types`.
pub(crate) fn failing_input_span(
    types: &[PgTypeOid],
    nodes: &[Option<&ast::Node>],
    failing: PgTypeOid,
    snapshot: &PgCatalog,
) -> Option<crate::error::SourceSpan> {
    let i = failing_input(types, failing, snapshot)?;
    nodes.get(i).and_then(|n| crate::error::expr_span(*n))
}

/// The position of the first input of (base) type `failing`.
fn failing_input(types: &[PgTypeOid], failing: PgTypeOid, snapshot: &PgCatalog) -> Option<usize> {
    types
        .iter()
        .position(|&t| t != oid::UNKNOWN && snapshot.unwrap_domain(t) == failing)
}

/// PG's `exprTypmod` for CASE / COALESCE / GREATEST / ARRAY[]: the typmod
/// every input agrees on once coerced to `common`. Coercing an input to a
/// different type (an untyped NULL included) leaves it without a typmod,
/// so only inputs already of the common type can agree.
pub(crate) fn agreed_typmod(inputs: &[ExprType], common: PgTypeOid) -> Option<i32> {
    let first = inputs.first()?.typmod?;
    inputs
        .iter()
        .all(|t| t.type_oid == common && t.typmod == Some(first))
        .then_some(first)
}

/// Whether no row can be what `facts` (this level's, added to what holds
/// around the expression) say: only a proven contradiction counts.
fn facts_unreachable(facts: crate::nonnull::Facts, ctx: Ctx<'_>) -> bool {
    let narrowed = ctx.null_ctx.with_local_facts(facts);
    let null_ctx = narrowed.as_ref().unwrap_or(ctx.null_ctx);
    let column = |c: &crate::nonnull::Col| {
        let col = ctx
            .scope
            .find_source(&c.0)?
            .columns
            .iter()
            .find(|sc| sc.name == c.1)?;
        Some((
            col.base_not_null,
            crate::nonnull::checks::Space::of(col.type_oid, col.collation, ctx.snapshot)
                .with_refinement(&col.refine),
        ))
    };
    null_ctx.unreachable(&column)
}

// ──────────────────────────────────────────────────────────────────────────────
// COALESCE — two-pass (PG chapter 10.5)
// ──────────────────────────────────────────────────────────────────────────────

/// Whether at least one of the plain columns among `args` is known
/// non-NULL where they are read (a disjunction: `a IS NOT NULL OR b IS NOT
/// NULL`, `CHECK (num_nonnulls(a, b) = 1)`).
pub(crate) fn some_column_non_null<'a>(
    args: impl IntoIterator<Item = Option<&'a ast::Node>>,
    ctx: Ctx<'_>,
) -> bool {
    let cols: Vec<crate::nonnull::Col> = args
        .into_iter()
        .filter_map(|a| crate::nonnull::plain_column(a?, ctx.scope).map(|(c, _)| c))
        .collect();
    cols.len() > 1 && ctx.null_ctx.some_non_null(&cols)
}

pub(crate) fn infer_coalesce(
    expr: &ast::CoalesceExpr,
    ctx: Ctx<'_>,
    params: &mut ParamCollector,
) -> Result<ExprType, AnalyzeError> {
    let Ctx { snapshot, .. } = ctx;
    // Pass 1: infer all args bottom-up. Bare string literals stay UNKNOWN —
    // exactly like PG's `select_common_type` — and get coerced (and their
    // content validated) under the resolved common type in pass 2, so
    // `COALESCE(int_col, '42')` is integer and `COALESCE(int_col, 'x')`
    // fails with PG's `invalid input syntax for type integer: "x"`.
    let mut args = Vec::with_capacity(expr.args.len());
    // Folding stops at the first non-NULL constant argument; past one that
    // may fold to one (see `foldable`), nothing is certainly folded either.
    // Past a literal one, the other arguments are certainly dropped, and
    // never checked.
    let literal_stop = expr
        .args
        .iter()
        .position(|a| super::plan_fold::certainly_non_null_constant(a.as_ref(), snapshot));
    let mut dead = false;
    // Whether each argument is folded away (certainly dropped or dead):
    // the narrowed second reading below skips those.
    let mut skipped: Vec<bool> = Vec::with_capacity(expr.args.len());
    for (i, arg) in expr.args.iter().enumerate() {
        let dropped = literal_stop.is_some_and(|stop| i > stop);
        skipped.push(dropped || dead);
        args.push(super::plan_fold::unless_dropped(dropped, || {
            super::plan_fold::unless_dead(dead, || {
                infer_expr(arg.as_ref(), ctx, params, TypeGoal::NONE)
            })
        })?);
        let folded = super::plan_fold::fold(arg.as_ref(), snapshot);
        // PostgreSQL 19 also drops the arguments after one proven non-NULL
        // (expr_is_nonnullable), unfolded.
        dead = dead
            || super::plan_fold::coalesce_stops_after(folded)
            || (!folded.known() && super::foldable::foldable(arg.as_ref(), ctx).value)
            || super::foldable::planner_nonnullable(arg.as_ref(), ctx);
    }

    // Resolve over the *full* arg list (unknowns included): the
    // all-identical fast path that preserves domains must see a NULL branch
    // — `COALESCE(d, NULL)` is the base type, `COALESCE(d, d)` stays `d`.
    let types: Vec<PgTypeOid> = args.iter().map(|t| t.type_oid).collect();
    let nodes: Vec<Option<&ast::Node>> = expr.args.iter().map(Option::as_ref).collect();
    let type_oid = select_common_type("COALESCE", &types, &nodes, snapshot)?;
    // Each argument is coerced to the common type, which may map it to NULL.
    let kept = coerce_branches(&mut args, &nodes, type_oid, snapshot);
    // Each argument is evaluated only where the ones before it are NULL, as
    // `CASE WHEN a IS NULL THEN b …` reads `b`: read it again knowing the
    // plain columns among them NULL (the conditions and CHECKs may then
    // prove it non-NULL, or its values) — the columns their coercion to the
    // common type keeps as they are: a cast function may map a non-NULL
    // one to NULL. And an argument is the result only where it isn't NULL
    // itself: one the facts prove always NULL there never is.
    let own = crate::nonnull::own_aliases(ctx.scope);
    let mut before_null = crate::nonnull::Facts::default();
    let mut result_reached: Vec<bool> = vec![true; expr.args.len()];
    if !crate::nonnull::disabled() {
        for (i, arg) in expr.args.iter().enumerate() {
            let column = arg
                .as_ref()
                .and_then(|a| crate::nonnull::plain_column(a, ctx.scope))
                .map(|(c, _)| c);
            // Reached where the ones before are NULL (and a column is not).
            let mut taken = before_null.clone();
            if let Some(c) = &column {
                taken.columns.insert(c.clone());
                taken.rels.insert(c.0.clone());
            }
            result_reached[i] = !facts_unreachable(taken.restricted_to(&own), ctx);
            if !before_null.nulls.is_empty()
                && !skipped[i]
                && let Some(narrowed) = ctx
                    .null_ctx
                    .with_local_facts(before_null.clone().restricted_to(&own))
            {
                let again = infer_expr(
                    arg.as_ref(),
                    ctx.with_null_ctx(&narrowed),
                    params,
                    TypeGoal::NONE,
                )?;
                let mut again = [again];
                coerce_branches(&mut again, &[nodes[i]], type_oid, snapshot);
                let [again] = again;
                if again.type_oid == args[i].type_oid {
                    args[i] = again;
                }
            }
            if let Some(c) = column
                && kept[i]
            {
                before_null.nulls.insert(c);
            }
        }
    }
    // NULL only when every argument is — not when the quals or CHECK
    // constraints say one of its (uncoerced) columns isn't.
    // Nor when no row can have its plain columns all NULL (what a NULL
    // result needs): what `CASE WHEN a IS NULL THEN b ELSE a END` finds
    // unreachable.
    let never_all_null = !before_null.nulls.is_empty()
        && !crate::nonnull::disabled()
        && facts_unreachable(before_null.clone().restricted_to(&own), ctx);
    let all_nullable = args.iter().all(|t| t.nullable)
        && !never_all_null
        && !some_column_non_null(kept_nodes(&expr.args, &kept), ctx);

    // Pass 2: back-fill UNKNOWN args with the resolved common type. Literal
    // content rejections propagate (PG raises them from this coercion).
    for (arg, t) in expr.args.iter().zip(&args) {
        if t.type_oid == oid::UNKNOWN {
            coerce_unknown_to(arg.as_ref(), ctx, params, type_oid)?;
        }
    }

    // A `$param` directly inside COALESCE is, by construction, expected to be
    // nullable — otherwise the COALESCE would be pointless. Override with
    // `$param!` to force non-null.
    for arg in &expr.args {
        if let Some(ast::Node::ParamRef(p)) = arg.as_ref() {
            params.infer_nullable(p.number, true);
        }
    }

    // Record what the lint's `redundant_null_check` rule reads: each
    // argument's own nullability (the coercion to the common type included —
    // it may map a value to NULL), and whether every argument keeps the
    // common type, which the fix that drops unused arguments requires. An
    // untyped literal (`COALESCE(name, '')`) takes whatever type the others
    // resolve to, so dropping it never changes the result type; a domain
    // argument next to one resolves to the base type and doesn't match.
    let args_nullable: Vec<bool> = expr
        .args
        .iter()
        .zip(&args)
        .map(|(arg, t)| match arg.as_ref() {
            // A bare parameter is nullable unless annotated (see above).
            Some(ast::Node::ParamRef(p)) => params.is_nullable(p.number),
            // So is a parameter anywhere in the argument: the caller may
            // pass NULL whatever the argument's own inference says.
            _ => t.nullable || has_param_ref(arg.as_ref()),
        })
        .collect();
    // The type modifier too: `COALESCE(vc, NULL)` of a `varchar(10)` is a
    // plain `varchar` (the arguments disagree), `vc` alone keeps its length.
    let result_typmod = agreed_typmod(&args, type_oid);
    let args_typed_as_result: Vec<bool> = args
        .iter()
        .map(|t| t.type_oid == type_oid && t.typmod == result_typmod)
        .collect();
    crate::pg_catalog::note_coalesce_fact(
        expr.location,
        &args_nullable,
        &args_typed_as_result,
        args.iter()
            .all(|t| t.type_oid == type_oid || t.type_oid == oid::UNKNOWN),
    );

    // The arguments the result can come from: none after the first that is
    // never NULL (its coercion to the common type included), which is
    // never reached.
    let reached = args_nullable
        .iter()
        .zip(&kept)
        .position(|(&nullable, &kept)| !nullable && kept)
        .map_or(args.len(), |i| i + 1);
    let branches: Vec<(Option<&ast::Node>, &ExprType)> = expr
        .args
        .iter()
        .map(Option::as_ref)
        .zip(&args)
        .take(reached)
        .enumerate()
        .filter(|(i, _)| result_reached.get(*i).copied().unwrap_or(true))
        .map(|(_, branch)| branch)
        .collect();
    let typmod = agreed_typmod(&args, type_oid);
    ctx.note_strict(
        expr.location,
        crate::nonnull::StrictNode::ExactFold,
        crate::nonnull::subst::folds_exactly(type_oid, typmod, snapshot),
    );
    ctx.note_strict(
        expr.location,
        crate::nonnull::StrictNode::FloatFold,
        crate::nonnull::subst::folds_as_float(type_oid, snapshot),
    );
    let mut out = ExprType::scalar_with_typmod(type_oid, all_nullable, typmod)
        .with_collation(derive_collation(&args, type_oid, snapshot)?)
        .with_elem_nullable(branches_elem_nullable(&branches, type_oid, snapshot))
        .with_refine(branches_refine(&branches, type_oid, snapshot))
        .with_elem_refine(branches_elem_refine(&branches, type_oid, snapshot));
    out.record_fields = branches_record_fields(&branches, type_oid);
    // PostgreSQL 19 relabels a COALESCE it folds to expose its collation
    // (applyRelabelType): planning keeps the parsed one.
    Ok(out)
}

/// Coerce each branch of a CASE / COALESCE / GREATEST / … to the common
/// type `common` ([`ExprType::note_coerced_to`]); per branch, whether it
/// is kept as it is — no cast function can map it to NULL.
pub(crate) fn coerce_branches(
    branches: &mut [ExprType],
    nodes: &[Option<&ast::Node>],
    common: PgTypeOid,
    snapshot: &PgCatalog,
) -> Vec<bool> {
    if nodes.len() == branches.len() {
        for (node, t) in nodes.iter().zip(branches.iter()) {
            crate::type_facts::note_conversion(*node, t.type_oid, common, false, snapshot);
        }
    }
    branches
        .iter_mut()
        .map(|t| {
            let kept = !super::coercion_can_return_null(t.type_oid, common, snapshot);
            t.note_coerced_to(common, snapshot);
            kept
        })
        .collect()
}

/// The nodes of `args` whose `kept` flag is set.
pub(crate) fn kept_nodes<'a>(
    args: &'a [Option<ast::Node>],
    kept: &'a [bool],
) -> impl Iterator<Item = Option<&'a ast::Node>> {
    args.iter()
        .zip(kept)
        .filter(|(_, k)| **k)
        .map(|(a, _)| a.as_ref())
}

/// The columns a condition proves part of the current grouping set:
/// `GROUPING(a, b) = 0` (a conjunct of it) holds exactly on the rows of
/// the grouping sets holding every argument — PG's `GroupingFunc` sets a
/// column's bit when the set omits it — where those columns carry the
/// group's own value, not a NULL standing for "all".
fn grouping_present_columns(
    cond: Option<&ast::Node>,
    scope: &crate::scope::Scope,
) -> Vec<crate::nonnull::Col> {
    let mut out = Vec::new();
    match cond {
        Some(ast::Node::BoolExpr(b)) if b.boolop == ast::BoolExprType::AndExpr => {
            for a in &b.args {
                out.extend(grouping_present_columns(a.as_ref(), scope));
            }
        }
        Some(ast::Node::AExpr(e))
            if e.kind == ast::AExprKind::AexprOp
                && extract_string_fields(&e.name).as_slice() == ["="] =>
        {
            let zero = |n: Option<&ast::Node>| {
                matches!(
                    n,
                    Some(ast::Node::AConst(c)) if matches!(
                        &**c,
                        ast::AConst {
                            val: Some(ast::AConstValue::Integer(i)),
                            ..
                        } if i.ival == 0
                    )
                )
            };
            fn grouping(n: Option<&ast::Node>) -> Option<&ast::GroupingFunc> {
                match n {
                    Some(ast::Node::GroupingFunc(g)) => Some(g),
                    _ => None,
                }
            }
            let (l @ Some(_), r @ Some(_)) = (&e.lexpr, &e.rexpr) else {
                return out;
            };
            let g = match (grouping(l.as_ref()), grouping(r.as_ref())) {
                (Some(g), _) if zero(r.as_ref()) => g,
                (_, Some(g)) if zero(l.as_ref()) => g,
                _ => return out,
            };
            for a in &g.args {
                if let Some(c) = crate::having::column_of(a.as_ref(), scope) {
                    out.push(c);
                }
            }
        }
        _ => {}
    }
    out
}

/// The element nullability of a COALESCE / CASE over `branches` (each
/// one's node and inferred type), whose result has type `common`: what
/// every branch that can be the (non-NULL) result says of its elements.
/// A NULL constant is never a non-NULL array, an untyped array literal
/// (`'{}'`) says by its content, a branch of the result's type by its own
/// knowledge, and so does one converted element by element through casts
/// that map no non-NULL element to NULL (`int[]` → `bigint[]`); any other
/// converted one says nothing.
pub(crate) fn branches_elem_nullable(
    branches: &[(Option<&ast::Node>, &ExprType)],
    common: PgTypeOid,
    snapshot: &PgCatalog,
) -> Option<bool> {
    coerce::element_type(snapshot.unwrap_domain(common), snapshot)?;
    let mut parts = Vec::with_capacity(branches.len());
    for (node, t) in branches {
        match node.as_ref() {
            Some(ast::Node::AConst(c)) if c.isnull => continue,
            Some(ast::Node::AConst(c)) if t.type_oid == oid::UNKNOWN => match &c.val {
                Some(ast::AConstValue::String(sv)) => parts.push(Some(
                    crate::literal_input::array_literal_may_contain_null(&sv.sval),
                )),
                _ => parts.push(None),
            },
            _ if snapshot.unwrap_domain(t.type_oid) == snapshot.unwrap_domain(common) => {
                parts.push(t.elem_nullable)
            }
            _ if coerce::element_type(snapshot.unwrap_domain(t.type_oid), snapshot).is_some()
                && !super::literals::array_cast_runs_function(t.type_oid, common, snapshot)
                && !super::coercion_can_null_elements(t.type_oid, common, snapshot) =>
            {
                parts.push(t.elem_nullable)
            }
            _ => parts.push(None),
        }
    }
    if parts.is_empty() {
        return None;
    }
    merge_elem_nullable(parts)
}

/// The row shape of a COALESCE / CASE / GREATEST / LEAST over `branches`
/// whose result is a `record` (or `record[]`): the one every branch that
/// can be the (non-NULL) result agrees on (see
/// [`super::merge_value_shapes`]). A NULL constant is never the result.
pub(crate) fn branches_record_fields(
    branches: &[(Option<&ast::Node>, &ExprType)],
    common: PgTypeOid,
) -> Option<super::RecordShape> {
    if !matches!(common, oid::RECORD | oid::RECORD_ARRAY) {
        return None;
    }
    super::merge_value_shapes(
        branches
            .iter()
            .filter(|(node, t)| {
                t.type_oid != oid::UNKNOWN
                    && !matches!(node, Some(ast::Node::AConst(c)) if c.isnull)
            })
            .map(|(_, t)| t.record_fields.as_ref()),
    )
}

/// What every non-NULL element of a COALESCE / CASE over `branches` is,
/// when its result is an array of type `common`: what every branch that
/// can be the result says of its elements, converted to `common`'s. A
/// NULL constant never is the result, an untyped array literal says by
/// its content.
pub(crate) fn branches_elem_refine(
    branches: &[(Option<&ast::Node>, &ExprType)],
    common: PgTypeOid,
    snapshot: &PgCatalog,
) -> crate::refine::Refinement {
    let Some(elem) = super::array_element_type(snapshot, common) else {
        return crate::refine::Refinement::NONE;
    };
    let parts: Vec<crate::refine::Refinement> = branches
        .iter()
        .filter_map(|(node, t)| match node.as_ref() {
            Some(ast::Node::AConst(c)) if c.isnull => None,
            Some(ast::Node::AConst(c)) if t.type_oid == oid::UNKNOWN => Some(match &c.val {
                Some(ast::AConstValue::String(sv)) => {
                    super::array_literal_elem_refine(&sv.sval, elem, snapshot)
                }
                _ => crate::refine::Refinement::NONE,
            }),
            _ => Some(t.elem_refine_converted(common, snapshot)),
        })
        .collect();
    crate::refine::Refinement::either(&parts)
}

/// The refinement of a COALESCE / CASE / GREATEST / LEAST over `branches`,
/// whose result has type `common`: what every branch that can be the
/// (non-NULL) result is, converted to `common`. A NULL constant never is.
pub(crate) fn branches_refine(
    branches: &[(Option<&ast::Node>, &ExprType)],
    common: PgTypeOid,
    snapshot: &PgCatalog,
) -> crate::refine::Refinement {
    let parts: Vec<crate::refine::Refinement> = branches
        .iter()
        .filter(|(node, _)| !matches!(node.as_ref(), Some(ast::Node::AConst(c)) if c.isnull))
        .map(|(_, t)| t.refine.converted(t.type_oid, common, snapshot))
        .collect();
    crate::refine::Refinement::either(&parts)
}

// ──────────────────────────────────────────────────────────────────────────────
// CASE — two-pass (PG chapter 10.5)
// ──────────────────────────────────────────────────────────────────────────────

/// PG's `transformCaseExpr`.
///
/// - Simple CASE (`CASE arg WHEN val …`): an untyped test expression is
///   forced to text first ("force it to text … good enough to handle the
///   sort of silly coding commonly seen"), then each WHEN becomes
///   `CaseTestExpr = val`, resolved as an ordinary `=` operator.
/// - Searched CASE: each WHEN condition is coerced to boolean.
/// - The result type is `select_common_type` over the ELSE result *first*
///   (`lcons(defresult, resultexprs)`; an omitted ELSE is a NULL), then the
///   THEN results in order — so `CASE WHEN b THEN varchar_col ELSE
///   char_col END` is bpchar.
pub(crate) fn infer_case(
    expr: &ast::CaseExpr,
    ctx: Ctx<'_>,
    params: &mut ParamCollector,
) -> Result<ExprType, AnalyzeError> {
    let Ctx { snapshot, .. } = ctx;
    let test_oid = match &expr.arg {
        arg @ Some(_) => {
            let t = infer_expr(arg.as_ref(), ctx, params, TypeGoal::NONE)?;
            if t.type_oid == oid::UNKNOWN {
                coerce_unknown_to(arg.as_ref(), ctx, params, oid::TEXT)?;
                Some(oid::TEXT)
            } else {
                Some(t.type_oid)
            }
        }
        None => None,
    };

    // Pass 1: WHEN conditions, then each THEN result with no goal — read
    // knowing what its WHEN being TRUE, and every earlier WHEN not being
    // TRUE, proves non-NULL. Facts are kept to this level's FROM entries.
    let own = crate::nonnull::own_aliases(ctx.scope);
    let mut not_taken = crate::nonnull::Facts::default();
    let mut results: Vec<(Option<&ast::Node>, ExprType)> = Vec::new();
    // Parallel to `results`: whether the branch can be the result — its
    // WHEN can be TRUE for some row, given the earlier WHENs not TRUE,
    // the conditions around the CASE and the constraints.
    let mut reached: Vec<bool> = Vec::new();
    // Whether no row can be what `facts` (this level's, added to what
    // holds around the CASE) say: only a proven contradiction counts.
    let unreachable = |facts: crate::nonnull::Facts| {
        let narrowed = ctx.null_ctx.with_local_facts(facts.restricted_to(&own));
        let null_ctx = narrowed.as_ref().unwrap_or(ctx.null_ctx);
        let column = |c: &crate::nonnull::Col| {
            let col = ctx
                .scope
                .find_source(&c.0)?
                .columns
                .iter()
                .find(|sc| sc.name == c.1)?;
            // A column refined to a few values (a CTE's `CASE … THEN 'a'
            // … THEN 'b' END`) holds no other.
            Some((
                col.base_not_null,
                crate::nonnull::checks::Space::of(col.type_oid, col.collation, snapshot)
                    .with_refinement(&col.refine),
            ))
        };
        null_ctx.unreachable(&column)
    };
    // Folding skips a branch whose WHEN is FALSE or NULL, and stops at one
    // that is TRUE: the planner never reaches what it drops.
    let test_fold = expr
        .arg
        .is_some()
        .then(|| super::plan_fold::fold(expr.arg.as_ref(), snapshot));
    let mut stopped = false;
    let mut certainly_stopped = false;
    // The planner drops a WHEN whose condition it folds to FALSE (its
    // result unfolded), and every one after a condition it folds to TRUE
    // (the ELSE too): past a condition that may fold, nothing is certainly
    // folded.
    let mut may_be_skipped = false;
    // The same from literal constants alone: code these certainly drop is
    // never checked. (A simple CASE compares the test expression, so its
    // WHENs are no literals.)
    let mut literal_stopped = false;
    let mut literal_when: Vec<(bool, bool)> = Vec::new();
    if expr.arg.is_none() {
        for arg in &expr.args {
            let Some(ast::Node::CaseWhen(when)) = arg.as_ref() else {
                continue;
            };
            let cond = when
                .expr
                .as_ref()
                .and_then(|c| super::plan_fold::certainly_true(Some(c), snapshot));
            let cond_dropped = literal_stopped;
            let result_dropped = literal_stopped || matches!(cond, Some(false));
            if cond == Some(true) {
                literal_stopped = true;
            }
            literal_when.push((cond_dropped, result_dropped));
        }
    }
    let literal_else_dropped = literal_stopped;
    let mut literal_index = 0;
    for arg in &expr.args {
        let Some(ast::Node::CaseWhen(when)) = arg.as_ref() else {
            continue;
        };
        let (literal_cond_dropped, literal_result_dropped) = literal_when
            .get(literal_index)
            .copied()
            .unwrap_or((false, false));
        literal_index += 1;
        let when_fold = super::plan_fold::case_when(test_fold, when.expr.as_ref(), snapshot);
        let cond_dead = stopped;
        let result_dead = stopped || !super::plan_fold::case_result_reached(when_fold);
        // Certainly, not just possibly: an earlier WHEN folds to TRUE, or
        // this one to FALSE or NULL.
        let certainly_folded_away = certainly_stopped
            || matches!(
                when_fold,
                super::plan_fold::Folded::Bool(false) | super::plan_fold::Folded::Null
            );
        certainly_stopped |= when_fold == super::plan_fold::Folded::Bool(true);
        stopped = stopped || super::plan_fold::case_stops_after(when_fold);
        let log = crate::nonnull::StrictLog::default();
        let mut taken = crate::nonnull::Facts::default();
        let mut simple_not_taken = crate::nonnull::Facts::default();
        if let cond @ Some(_) = &when.expr {
            let _skipped = super::skipped_if(may_be_skipped);
            let cond_ctx = ctx.logging_strictness(&log);
            match (test_oid, &expr.arg) {
                (Some(test_oid), test @ Some(_)) => {
                    super::plan_fold::unless_dead(cond_dead, || {
                        infer_synthetic_op(
                            "=",
                            typed_null(test_oid).as_ref(),
                            cond.as_ref(),
                            when.location,
                            cond_ctx,
                            params,
                        )
                    })?;
                    // `test = value` TRUE: both non-NULL, if `=` is strict
                    // — and a column test equals a constant value. Not
                    // TRUE, a non-NULL test column isn't that value.
                    if log.is_strict(when.location, crate::nonnull::StrictNode::Op) {
                        taken = crate::nonnull::nonnullable(
                            test.as_ref(),
                            false,
                            ctx.scope,
                            &log,
                            snapshot,
                        )
                        .union(crate::nonnull::nonnullable(
                            cond.as_ref(),
                            false,
                            ctx.scope,
                            &log,
                            snapshot,
                        ));
                        // Only the built-in `=` says the column holds
                        // that value (or, not TRUE, doesn't).
                        if !crate::nonnull::disabled()
                            && log.is_strict(
                                when.location,
                                crate::nonnull::StrictNode::BuiltinCompare,
                            )
                            && let Some(test) = test.as_ref()
                            && let Some((col, t)) =
                                crate::nonnull::compared_column(test, ctx.scope, snapshot)
                            && let Some(v) = crate::nonnull::literal_for(cond.as_ref(), t, snapshot)
                        {
                            let p = crate::nonnull::ValPred::In(vec![v.clone()]);
                            taken.equals.insert(col.clone(), v);
                            taken.preds.push((col.clone(), p.clone()));
                            simple_not_taken.preds.push((col, p.negated()));
                        }
                    }
                }
                // `argument of CASE/WHEN must be type boolean, not type X` —
                // wording and ordering live in the shared clause walker.
                _ => {
                    let cond_type = super::plan_fold::unless_dropped(literal_cond_dropped, || {
                        super::plan_fold::unless_dead(cond_dead, || {
                            crate::clause::coerce_clause_expr(
                                cond.as_ref(),
                                cond_ctx,
                                params,
                                crate::clause::ClauseKind::CaseWhen,
                            )
                        })
                    })?;
                    // Whether the condition is a plain boolean never NULL:
                    // the `simplifiable_case` lint rule reads it. A
                    // parameter may be passed NULL whatever its inferred
                    // nullability.
                    crate::pg_catalog::note_case_condition_not_null(
                        when.location,
                        cond_type.type_oid == oid::BOOL
                            && !cond_type.nullable
                            && !super::has_param_ref(cond.as_ref()),
                    );
                    taken =
                        crate::nonnull::nonnullable(cond.as_ref(), true, ctx.scope, &log, snapshot);
                }
            }
        }
        // (A WHEN folding to a known constant was followed above.)
        may_be_skipped |= !when_fold.known()
            && super::foldable::case_test_may_fold(expr.arg.as_ref(), when.expr.as_ref(), ctx);
        // Untyped string literals stay UNKNOWN for branch reconciliation and
        // are validated under the resolved common type in pass 2.
        if let result @ Some(_) = &when.result {
            let _skipped = super::skipped_if(may_be_skipped);
            // A WHEN the facts refute is never TRUE: its result is still
            // analyzed and takes part in the result type, but is never the
            // CASE's value.
            let when_reached = !unreachable(not_taken.clone().union(taken.clone()));
            // A simple CASE's `test = value` says of a column test what the
            // same comparison written in a searched CASE does.
            crate::pg_catalog::note_case_when_reached(when.location, when_reached);
            // A result the planner folds away (its WHEN folds to FALSE, or
            // an earlier one to TRUE) is never the CASE's value either.
            reached.push(when_reached && !certainly_folded_away && !literal_result_dropped);
            let facts = not_taken.clone().union(taken).restricted_to(&own);
            let mut narrowed = ctx.null_ctx.with_local_facts(facts);
            // `WHEN grouping(g) = 0`: the row's grouping set holds `g`.
            let present = match (&expr.arg, &when.expr) {
                (None, cond @ Some(_)) => grouping_present_columns(cond.as_ref(), ctx.scope),
                _ => Vec::new(),
            };
            if !present.is_empty() {
                let mut n = narrowed.unwrap_or_else(|| ctx.null_ctx.clone());
                for c in &present {
                    n.grouping_omitted.remove(c);
                }
                narrowed = Some(n);
            }
            let result_ctx = match &narrowed {
                Some(n) => ctx.with_null_ctx(n),
                None => ctx,
            };
            results.push((
                result.as_ref(),
                super::plan_fold::unless_dropped(literal_result_dropped, || {
                    super::plan_fold::unless_dead(result_dead, || {
                        infer_expr(result.as_ref(), result_ctx, params, TypeGoal::NONE)
                    })
                })?,
            ));
        }
        if let (None, cond @ Some(_)) = (&expr.arg, &when.expr) {
            not_taken = not_taken.union(crate::nonnull::nonnullable_unless_true(
                cond.as_ref(),
                ctx.scope,
                &log,
                snapshot,
            ));
            // Not taken, the whole WHEN is not TRUE: the ways it can be so,
            // for the CHECK reasoning of the entry its columns name. (Read
            // as one expression: `NOT (A AND B)` is not a conjunction of
            // each side's not being TRUE. A simple CASE's `test = value`
            // when is no such reading here.)
            not_taken.add_clauses(crate::nonnull::qual_clauses_not_true(
                cond.as_ref(),
                ctx.scope,
                &log,
                snapshot,
            ));
            if crate::pg_catalog::collecting_column_ref_bindings() {
                crate::pg_catalog::note_case_when_passed(
                    when.location,
                    !unreachable(not_taken.clone()),
                );
            }
        }
        // The WHEN is part of whatever expression the caller logs.
        if let Some(outer) = ctx.strict_log {
            outer.absorb(&log);
        }
        not_taken = not_taken.union(simple_not_taken);
        if expr.arg.is_some() && crate::pg_catalog::collecting_column_ref_bindings() {
            crate::pg_catalog::note_case_when_passed(
                when.location,
                !unreachable(not_taken.clone()),
            );
        }
    }
    // No WHEN being TRUE may be impossible: then the ELSE (or the
    // implicit NULL) is never the result.
    let else_unreachable = unreachable(not_taken.clone());
    // Whether an omitted ELSE may be the result: the `case_without_else`
    // lint rule reads it.
    if expr.defresult.is_none() {
        crate::pg_catalog::note_case_else_reachable(
            expr.location,
            !(else_unreachable || literal_else_dropped),
        );
    }
    // The ELSE result (or PG's implicit `ELSE NULL`) leads the list.
    let default = match &expr.defresult {
        d @ Some(_) => {
            let _skipped = super::skipped_if(may_be_skipped);
            let narrowed = ctx.null_ctx.with_local_facts(not_taken.restricted_to(&own));
            let default_ctx = match &narrowed {
                Some(n) => ctx.with_null_ctx(n),
                None => ctx,
            };
            Some((
                d.as_ref(),
                super::plan_fold::unless_dropped(literal_else_dropped, || {
                    super::plan_fold::unless_dead(stopped, || {
                        infer_expr(d.as_ref(), default_ctx, params, TypeGoal::NONE)
                    })
                })?,
            ))
        }
        None => None,
    };
    let mut inputs: Vec<ExprType> = Vec::with_capacity(results.len() + 1);
    inputs.push(
        default
            .as_ref()
            .map(|(_, t)| t.clone())
            .unwrap_or_else(|| ExprType::scalar(oid::UNKNOWN, true)),
    );
    inputs.extend(results.iter().map(|(_, t)| t.clone()));

    let types: Vec<PgTypeOid> = inputs.iter().map(|t| t.type_oid).collect();
    // Parallel to `types` (the implicit ELSE NULL has no node: an untyped
    // NULL never fails the match).
    let nodes: Vec<Option<&ast::Node>> = std::iter::once(default.as_ref().and_then(|(n, _)| *n))
        .chain(results.iter().map(|(n, _)| *n))
        .collect();
    let type_oid = select_common_type("CASE", &types, &nodes, snapshot)?;

    // Pass 2: back-fill UNKNOWN results with the common type. Literal
    // content rejections propagate (PG raises them from this coercion).
    for (node, t) in default.iter().chain(results.iter()) {
        if t.type_oid == oid::UNKNOWN {
            coerce_unknown_to(*node, ctx, params, type_oid)?;
        }
    }
    // Each result is coerced to the common type, which may map it to NULL.
    coerce_branches(&mut inputs, &nodes, type_oid, snapshot);

    // Which inputs can be the result: the ELSE (input 0) unless no row
    // reaches it, each THEN unless its WHEN is refuted. The others still
    // take part in the result type, typmod and collation, as in PG.
    let else_folded_away = literal_else_dropped || certainly_stopped;
    let can_be_result: Vec<bool> = std::iter::once(!else_unreachable && !else_folded_away)
        .chain(reached.iter().copied())
        .collect();
    let nullable = inputs
        .iter()
        .zip(&can_be_result)
        .any(|(t, &can)| t.nullable && can);
    // Collations merge in tree order: THEN results, then ELSE.
    let collation = derive_collation(inputs[1..].iter().chain(&inputs[..1]), type_oid, snapshot)?;
    // (The implicit ELSE NULL is never a non-NULL array.)
    // (Nor is a branch that can't be the result.)
    let branches: Vec<(Option<&ast::Node>, &ExprType)> = default
        .iter()
        .map(|d| (d, !else_unreachable && !else_folded_away))
        .chain(results.iter().zip(reached.iter().copied()))
        .filter(|(_, can)| *can)
        .map(|((n, t), _)| (*n, t))
        .collect();
    let typmod = agreed_typmod(&inputs, type_oid);
    ctx.note_strict(
        expr.location,
        crate::nonnull::StrictNode::ExactFold,
        crate::nonnull::subst::folds_exactly(type_oid, typmod, snapshot),
    );
    ctx.note_strict(
        expr.location,
        crate::nonnull::StrictNode::FloatFold,
        crate::nonnull::subst::folds_as_float(type_oid, snapshot),
    );
    let mut out = ExprType::scalar_with_typmod(type_oid, nullable, typmod)
        .with_collation(collation)
        .with_elem_nullable(branches_elem_nullable(&branches, type_oid, snapshot))
        .with_refine(branches_refine(&branches, type_oid, snapshot))
        .with_elem_refine(branches_elem_refine(&branches, type_oid, snapshot));
    out.record_fields = branches_record_fields(&branches, type_oid);
    // PostgreSQL 19 relabels a CASE it folds to expose its collation
    // (applyRelabelType): planning keeps the parsed one.
    Ok(out)
}
