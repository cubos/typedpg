use super::*;
use typedpg_pg_query::ast;

// ──────────────────────────────────────────────────────────────────────────────
// Subqueries (SubLink)
// ──────────────────────────────────────────────────────────────────────────────

pub(crate) fn infer_sublink(
    sub: &ast::SubLink,
    ctx: Ctx<'_>,
    params: &mut ParamCollector,
) -> Result<ExprType, AnalyzeError> {
    let Ctx {
        scope, snapshot, ..
    } = ctx;
    let sub_type = sub.sub_link_type;

    match sub_type {
        ast::SubLinkType::ExistsSublink => {
            // Walk the subselect to collect any params referenced inside —
            // without this, `EXISTS(SELECT 1 FROM t WHERE x = $p1)` would
            // drop `$p1` from the param list entirely. Outer scope is
            // seeded so correlated refs (`outer.col`) resolve correctly
            // and feed types into the param resolver.
            if let Some(ast::Node::SelectStmt(sel)) = &sub.subselect {
                // What the subquery's WHERE proves of this level's columns
                // holds whenever EXISTS is TRUE (see `capture_correlation`).
                // `simplify_EXISTS_query` discards the target list, ORDER
                // BY, DISTINCT, … before the subquery is planned: only its
                // FROM and WHERE are certainly folded.
                let (analyzed, facts) = crate::nonnull::capture_correlation(sel, || {
                    crate::resolve::analyze_exists(sel, || {
                        crate::resolve::analyze_correlated_select(
                            sel,
                            snapshot,
                            params,
                            scope,
                            ctx.null_ctx,
                        )
                    })
                });
                analyzed?;
                if let Some(log) = ctx.strict_log {
                    log.note_correlated(sub.location, facts);
                }
            }
            Ok(ExprType::scalar(oid::BOOL, false))
        }
        ast::SubLinkType::ExprSublink => {
            if let Some(ast::Node::SelectStmt(sel)) = &sub.subselect {
                let (first, min_one_row) = single_sublink_column(sub, sel, ctx, params)?;
                // A row always comes back (more than one is an error): the
                // value is NULL only when the column is.
                let nullable = if min_one_row { first.nullable } else { true };
                // The sublink carries its column's collation, implicitly,
                // and its value — what is known of it, an array's elements
                // included (no row is NULL, not an array with other
                // elements).
                // Planned, it is a Param collated like the planned
                // subquery's column (make_subplan).
                let mut t = ExprType::scalar_with_typmod(first.type_oid, nullable, first.typmod)
                    .with_collation(first.sublink_collation())
                    .with_elem_nullable(first.elem_nullable)
                    .with_elem_refine(first.elem_refine.clone())
                    .with_refine(first.refine.clone());
                t.planned = first.planned;
                // A record (or records) keeps its column's row shape, which
                // PG doesn't see: the SubLink is typed plain `record`.
                if matches!(first.type_oid, oid::RECORD | oid::RECORD_ARRAY) {
                    t.record_fields = first
                        .record_fields
                        .as_ref()
                        .map(|s| super::RecordShape::hidden(s.fields.clone()));
                }
                return Ok(t);
            }
            Ok(ExprType::scalar(oid::UNKNOWN, true))
        }
        ast::SubLinkType::AnySublink | ast::SubLinkType::AllSublink => {
            // Walk the subselect so params inside `col = ANY(SELECT …)` /
            // `col = ALL(SELECT …)` are collected with the right types.
            if let Some(ast::Node::SelectStmt(sel)) = &sub.subselect {
                let (analyzed, own) = crate::nonnull::capture_own(sel, || {
                    crate::resolve::analyze_correlated_select(
                        sel,
                        snapshot,
                        params,
                        scope,
                        ctx.null_ctx,
                    )
                });
                let (cols, _) = analyzed?;

                // Arity check: `lhs IN (SELECT …)` / `lhs = ANY(SELECT …)`
                // requires the LHS and the subquery to match column counts.
                // PG rejects mismatches with `subquery has too many columns`
                // or `subquery has too few columns`.
                // A ROW's arguments go through transformExpressionList,
                // which expands `t.*` / `(expr).*` into their columns.
                let lhs_row: Option<std::borrow::Cow<'_, [Option<ast::Node>]>> =
                    match sub.testexpr.as_ref() {
                        Some(ast::Node::RowExpr(r)) => Some(expand_row_args(&r.args, ctx, params)?),
                        _ => None,
                    };
                let lhs_arity = lhs_row.as_ref().map_or(1, |r| r.len());
                if lhs_arity != cols.len() {
                    let pg_msg = if cols.len() < lhs_arity {
                        "subquery has too few columns"
                    } else {
                        "subquery has too many columns"
                    };
                    return Err(AnalyzeError::Invalid(format!(
                        "{pg_msg} (subquery has {}, lhs has {lhs_arity})",
                        cols.len(),
                    )));
                }

                // Resolve the comparison operator between each LHS expression
                // and the matching subquery column. PG applies the same
                // operator-resolution rules here as for a plain `a OP b`, so
                // `int_col IN (SELECT text_col …)` is rejected with
                // `operator does not exist: integer = text`. The LHS lives in
                // `testexpr` and is *only* reachable through this SubLink, so we
                // must walk it here — that also pins LHS params/columns.
                let lhs_nodes: Vec<Option<&ast::Node>> = match &lhs_row {
                    Some(r) => r.iter().map(Option::as_ref).collect(),
                    None => std::iter::once(sub.testexpr.as_ref())
                        .filter(|t| t.is_some())
                        .collect(),
                };
                // `oper_name` is `=` for `IN`, or the written operator for
                // `<op> ANY/ALL`. Default to `=` if the parser left it empty.
                let op_name = {
                    let joined = extract_string_fields(&sub.oper_name).join(".");
                    if joined.is_empty() {
                        "=".to_string()
                    } else {
                        joined
                    }
                };
                if sub_type == ast::SubLinkType::AnySublink
                    && op_name == "="
                    && let (Some(own), Some(log)) = (own, ctx.strict_log)
                    && let Some(facts) = same_row_facts(sub, sel, &own, scope, snapshot)
                {
                    log.note_correlated(sub.location, facts);
                }
                // `x op ANY (SELECT …)` is NULL or FALSE for a NULL `x` when
                // every comparison is strict (a row's `=` is an AND of its
                // fields' comparisons, never TRUE with a NULL field).
                let mut strict = sub_type == ast::SubLinkType::AnySublink
                    && (lhs_row.is_none() || op_name == "=");
                // ExecScanSubPlan: ANY / ALL is NULL only when some
                // comparison is and none decides the result — never when
                // both sides of every comparison are non-NULL and the
                // operator can't yield NULL for non-NULL inputs (an empty
                // subquery gives FALSE / TRUE).
                let mut result_nullable = false;
                let mut lhs_nullable = false;
                let mut subquery_nullable = false;
                // Every comparison's function is STRICT, and so is each
                // implicit coercion of its operands to the declared types.
                let mut operators_strict = true;
                let mut ops = Vec::with_capacity(lhs_nodes.len());
                for (lhs_node, col) in lhs_nodes.iter().zip(cols.iter()) {
                    let lhs = infer_expr(*lhs_node, ctx, params, TypeGoal::NONE)?;
                    let l_oid = lhs.type_oid;
                    let r_oid = col.type_oid;
                    result_nullable |= lhs.nullable || col.nullable;
                    lhs_nullable |= lhs.nullable;
                    subquery_nullable |= col.nullable;
                    let found = snapshot.find_operator(&op_name, Some(l_oid), r_oid);
                    // make_row_comparison_op, which compares even a single
                    // column: each operator must yield boolean (42804).
                    if let Some(op) = &found
                        && op.result_type_oid != oid::BOOL
                    {
                        let name =
                            crate::ddl::util::format_type_for_message(snapshot, op.result_type_oid);
                        return Err(crate::pgmsg::row_comparison_operator_not_boolean(&name));
                    }
                    ops.push(found.clone());
                    operators_strict &= found.as_ref().is_some_and(|op| {
                        ctx.proc_is_strict(op.code)
                            && op
                                .left_type_oid
                                .is_none_or(|d| ctx.coercion_is_strict(l_oid, d))
                            && ctx.coercion_is_strict(r_oid, op.right_type_oid)
                    });
                    match found {
                        Some(op) if l_oid != oid::UNKNOWN && r_oid != oid::UNKNOWN => {
                            strict &= ctx.proc_is_strict(op.code);
                            let builtin = op
                                .code
                                .and_then(|c| snapshot.pg_proc.get(&c))
                                .is_some_and(|p| Some(p.pronamespace) == snapshot.pg_catalog_oid());
                            // (Coercing either side to the operator's
                            // declared types may map it to NULL.)
                            result_nullable |= !builtin
                                || operator_call_nullable(
                                    snapshot,
                                    &op_name,
                                    &op,
                                    Some(l_oid),
                                    r_oid,
                                );
                        }
                        _ => {
                            strict = false;
                            result_nullable = true;
                        }
                    }
                    // An UNKNOWN side (bare literal / unpinned param) is coerced
                    // by PG to its peer — pin params and skip the rejection.
                    if l_oid == oid::UNKNOWN {
                        if r_oid != oid::UNKNOWN {
                            coerce_unknown_to(
                                *lhs_node,
                                ctx,
                                params,
                                snapshot.unwrap_domain(r_oid),
                            )?;
                        }
                        continue;
                    }
                    if r_oid == oid::UNKNOWN {
                        continue;
                    }
                    if snapshot
                        .find_operator(&op_name, Some(l_oid), r_oid)
                        .is_none()
                    {
                        let left_pg = crate::ddl::util::format_type_for_message(snapshot, l_oid);
                        let right_pg = crate::ddl::util::format_type_for_message(snapshot, r_oid);
                        // PG positions it at the sublink's operator (`IN`,
                        // `= ANY`, the row comparison's `=`).
                        let span = crate::error::SourceSpan::from_node_token(sub.location)
                            .or_else(|| crate::error::SourceSpan::from_location(sub.location));
                        let err = crate::pgmsg::operator_does_not_exist(
                            &left_pg, &op_name, &right_pg, span,
                        );
                        return Err(crate::expr::operators::with_cast_note(
                            err, snapshot, &op_name, l_oid, r_oid,
                        )
                        .finalize_implicit());
                    }
                }
                // A row is compared by make_row_comparison_op.
                if lhs_row.is_some() {
                    check_row_comparison_interpretation(snapshot, &op_name, &ops, sub.location)?;
                }
                // `x = ANY (SELECT …)` (`IN`) and `x <> ALL (SELECT …)`,
                // the two forms whose negation / reading has NOT IN's NULL
                // trap.
                if (sub_type == ast::SubLinkType::AnySublink && op_name == "=")
                    || (sub_type == ast::SubLinkType::AllSublink && op_name == "<>")
                {
                    crate::pg_catalog::note_sublink_nullability(
                        sub.location,
                        lhs_nullable,
                        subquery_nullable,
                        operators_strict,
                    );
                }
                ctx.note_strict(sub.location, crate::nonnull::StrictNode::Sublink, strict);
                return Ok(ExprType::scalar(oid::BOOL, result_nullable));
            }
            Ok(ExprType::scalar(oid::BOOL, true))
        }
        ast::SubLinkType::ArraySublink => {
            // `ARRAY(SELECT expr FROM …)` — returns an array of the subquery's
            // single output column. The array itself is always NOT NULL (an
            // empty result produces `{}`, not NULL), even though individual
            // elements may be nullable. PG (`get_promoted_array_type`): the
            // column's array type; failing that, when the column is itself
            // an array, that same array type (a multi-dimensional array).
            // `int2vector` / `oidvector` are true arrays that have an array
            // type, so they get `int2vector[]` / `oidvector[]`.
            let mut array_oid = oid::UNKNOWN;
            let mut typmod = None;
            let mut collation = super::DerivedCollation::default();
            let mut elem_nullable = None;
            let mut elem_refine = crate::refine::Refinement::NONE;
            let mut planned = super::Planned::AsParsed;
            let mut record_fields = None;
            if let Some(ast::Node::SelectStmt(sel)) = &sub.subselect {
                let (first, _) = single_sublink_column(sub, sel, ctx, params)?;
                // The column's records are the array's elements (or its
                // sub-arrays'), with their row shape.
                if matches!(first.type_oid, oid::RECORD | oid::RECORD_ARRAY) {
                    record_fields = first
                        .record_fields
                        .as_ref()
                        .map(|s| super::RecordShape::hidden(s.fields.clone()));
                }
                // The array carries the column's typmod (exprTypmod of an
                // ARRAY sublink is its subquery column's) and, implicitly,
                // its collation.
                typmod = first.typmod;
                collation = first.sublink_collation();
                planned = first.planned;
                let elem = first.type_oid;
                let elem_array = snapshot.array_type_of(elem);
                // The elements are the column's values (or, for an array
                // column, the multidimensional result's sub-arrays' elements:
                // a NULL sub-array fails, "cannot accumulate null arrays").
                elem_nullable = if elem_array.is_some() {
                    Some(first.nullable)
                } else {
                    first.elem_nullable
                };
                elem_refine = if elem_array.is_some() {
                    first.refine.clone()
                } else {
                    first.elem_refine.clone()
                };
                array_oid = match elem_array {
                    Some(array) => array,
                    None if crate::coerce::element_type(elem, snapshot).is_some() => elem,
                    None => {
                        return Err(crate::pgmsg::no_array_type_for(
                            &crate::ddl::util::format_type_for_message(snapshot, elem),
                        ));
                    }
                };
            }
            let mut t = ExprType::scalar_with_typmod(array_oid, false, typmod)
                .with_collation(collation)
                .with_elem_nullable(elem_nullable)
                .with_elem_refine(elem_refine);
            t.planned = planned;
            t.record_fields = record_fields;
            Ok(t)
        }
        _ => Err(crate::error::RawError::unsupported(
            format!(
                "typedpg does not support {} subqueries yet",
                sub_type.c_name()
            ),
            crate::error::SourceSpan::from_location(sub.location),
            None,
        )
        .finalize_implicit()),
    }
}

/// The single output column of an EXPR / ARRAY sublink's subquery, as PG's
/// `transformSubLink` requires: no column is `subquery must return a column`,
/// more than one is `subquery must return only one column` (both 42601).
/// An unknown-typed target (`SELECT NULL`, `SELECT 'x'`, `SELECT $1`) has
/// already been resolved to text by the subquery's own
/// `resolveTargetListUnknowns`, so a bare untyped param is pinned to text.
/// Also tells whether the subquery always yields a row (see
/// [`crate::resolve::LevelSummary::min_one_row`]).
fn single_sublink_column(
    sub: &ast::SubLink,
    sel: &ast::SelectStmt,
    ctx: Ctx<'_>,
    params: &mut ParamCollector,
) -> Result<(crate::resolve::RawColumn, bool), AnalyzeError> {
    // A scalar or ARRAY sublink is a SubPlan or an InitPlan.
    let (cols, _) =
        super::plan_fold::with_next_level(super::plan_fold::NextLevel::Subplan, || {
            crate::resolve::analyze_correlated_select(
                sel,
                ctx.snapshot,
                params,
                ctx.scope,
                ctx.null_ctx,
            )
        })?;
    let min_one_row = crate::resolve::take_level_summary().min_one_row;
    let span = crate::error::SourceSpan::from_location(sub.location);
    let mut cols = cols.into_iter();
    let Some(mut first) = cols.next() else {
        return Err(crate::error::RawError::new(
            AnalyzeError::SyntaxError("subquery must return a column".to_string()),
            span,
            None,
        )
        .finalize_implicit());
    };
    if cols.next().is_some() {
        return Err(crate::pgmsg::subquery_must_return_one_column(span).finalize_implicit());
    }
    if first.type_oid == oid::UNKNOWN {
        if let [target] = sel.target_list.as_slice()
            && let Some(ast::Node::ResTarget(rt)) = target.as_ref()
            && let Some(ast::Node::ParamRef(p)) = rt.val.as_ref()
            && params.get(p.number) == oid::UNKNOWN
        {
            params.record(p.number, oid::TEXT);
        }
        first.type_oid = oid::TEXT;
    }
    Ok((first, min_one_row))
}

/// What `k IN (SELECT k FROM t … FOR UPDATE)` being TRUE proves of the row
/// of `t` it tests, `k` a key of `t` and the subquery a plain one over `t`
/// alone: everything the subquery's WHERE proves of its rows, read of that
/// row — the queue claim, `UPDATE t … WHERE id IN (SELECT id FROM t WHERE
/// … FOR UPDATE SKIP LOCKED)`. `None` unless all of it holds:
///
/// - the tested expression is a column of a FROM entry of this level, over
///   a plain table (no partitions or inheritance children: a key is unique
///   in one table), and the subquery selects that column of its single FROM
///   item, the same table;
/// - a unique, non-partial index on that column alone, of its collation,
///   makes the row with the value the row the subquery returned;
/// - the subquery locks that row — FOR UPDATE, NO KEY UPDATE or SHARE,
///   each conflicting with any update. A statement may read a row anew
///   (EvalPlanQual: an UPDATE's or a locking SELECT's re-fetched target)
///   after the subquery read it; a lock taken while the subquery checks
///   its WHERE on the row's newest version keeps that version until the
///   transaction ends.
fn same_row_facts(
    sub: &ast::SubLink,
    sel: &ast::SelectStmt,
    own: &crate::nonnull::OwnRows,
    scope: &Scope,
    snapshot: &PgCatalog,
) -> Option<crate::nonnull::Facts> {
    use ast::LockClauseStrength as S;
    let ((outer, column), _) = crate::nonnull::plain_column(sub.testexpr.as_ref()?, scope)?;
    let [(inner, Some(relid))] = own.sources.as_slice() else {
        return None;
    };
    let (target_alias, target_column) = own.target.as_ref()?;
    if target_alias != inner || *target_column != column {
        return None;
    }
    let source = scope.sources.iter().find(|s| s.alias == outer)?;
    if source.relid != Some(*relid) {
        return None;
    }
    let plain_table = snapshot
        .pg_class
        .get(relid)
        .is_some_and(|c| c.relkind == crate::pg_catalog::RelKind::Table)
        && !snapshot.pg_inherits.iter().any(|i| i.inhparent == *relid);
    if !plain_table {
        return None;
    }
    let attr = snapshot
        .attributes_of(*relid)
        .iter()
        .find(|a| a.attname == column && a.attnum > 0)?;
    // A deferrable unique index proves no uniqueness here: mid-transaction
    // duplicates under it are possible until COMMIT.
    let keyed = snapshot.pg_index.values().any(|idx| {
        idx.indrelid == *relid
            && idx.indisunique
            && !idx.indisexclusion
            && idx.indpred.is_none()
            && idx.indnkeyatts == 1
            && idx.indkey.first() == Some(&attr.attnum)
            && idx.indcollation.first().copied().flatten() == attr.attcollation
            && !snapshot.invalid_indexes.contains(&idx.indexrelid)
            && !snapshot.nonimmediate_indexes.contains(&idx.indexrelid)
    });
    let locked =
        sel.locking_clause.iter().any(|l| match l.as_ref() {
            Some(ast::Node::LockingClause(lc)) => matches!(
                lc.strength,
                S::LcsForupdate | S::LcsFornokeyupdate | S::LcsForshare
            ) && (lc.locked_rels.is_empty()
                || lc.locked_rels.iter().any(
                    |r| matches!(r.as_ref(), Some(ast::Node::RangeVar(rv)) if rv.relname == *inner),
                )),
            _ => false,
        });
    (keyed && locked).then(|| own.facts.moved(inner, &outer))
}
