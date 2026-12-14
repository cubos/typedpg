//! Assignment targets shared by UPDATE SET, ON CONFLICT DO UPDATE SET,
//! MERGE ... UPDATE SET and INSERT column lists: multi-column assignments
//! (`SET (a, b) = …`), subscripted / field assignments (`SET arr[1] = …`,
//! `SET p.x = …`) and PG's duplicate-target rules.

use super::*;
use typedpg_pg_query::{NodeBox, ast};

/// What an assignment target (`col`, `col[i]`, `col.f[i]`, …) expects.
pub(crate) struct AssignTarget {
    /// The type the assigned value is coerced to.
    pub type_oid: PgTypeOid,
    /// The type modifier that coercion passes on (see `TypeGoal::typmod`).
    pub typmod: Option<i32>,
    /// The target carries indirection: the value lands inside the column,
    /// so the column-level NOT NULL / typmod checks don't apply.
    pub indirected: bool,
    /// PG's wording on a coercion failure (`transformAssignmentIndirection`):
    /// `subscripted assignment to "x"` after a subscript step, `subfield
    /// "x"` after a field step.
    last_step: Option<(bool, String)>,
    /// Whether the first indirection step is a subscript (`None` without
    /// indirection) — PG words a DEFAULT assigned through it after it.
    first_step_is_subscript: Option<bool>,
}

/// Walk `indirection` from column `tc` like PG's
/// `transformAssignmentIndirection` (parse_target.c): a run of subscripts
/// steps into the container's element (a slice keeps the array type; jsonb
/// subscripts yield jsonb), a field name steps into a composite's attribute.
/// Subscript expressions are inferred (array subscripts are integers, jsonb
/// ones text or integer) so their parameters are typed.
pub(crate) fn assignment_target(
    tc: &crate::pg_catalog::PgAttribute,
    indirection: &[Option<ast::Node>],
    ctx: Ctx<'_>,
    params: &mut ParamCollector,
) -> Result<AssignTarget, AnalyzeError> {
    let snapshot = ctx.snapshot;
    let mut ty = tc.atttypid;
    // The typmod the value's coercion passes on: the column's, which an
    // array's elements share; a field's own.
    let mut typmod = snapshot.effective_typmod(tc.atttypid, tc.atttypmod);
    let mut target_name = tc.attname.clone();
    let mut last_step = None;
    let mut i = 0;
    while i < indirection.len() {
        match indirection[i].as_ref() {
            Some(ast::Node::AIndices(_)) => {
                let mut run: Vec<&ast::AIndices> = Vec::new();
                while let Some(ast::Node::AIndices(ai)) =
                    indirection.get(i).and_then(|n| n.as_ref())
                {
                    run.push(ai);
                    i += 1;
                }
                // transformContainerSubscripts serves assignments too: the
                // same subscriptability, slice and subscript-type rules, and
                // the value lands in the element (or slice) type.
                let container = expr::ExprType::scalar(ty, true);
                let elem =
                    expr::transform_container_subscripts(&container, &run, ctx, params)?.type_oid;
                // transformAssignmentSubscripts: an `int2vector` / `oidvector`
                // is assigned into as the `int2[]` / `oid[]` it subscripts as
                // (transformContainerType), which has no cast back to it.
                let smashed = match snapshot.unwrap_domain(ty) {
                    crate::pg_catalog::oid::INT2VECTOR => Some(crate::pg_catalog::oid::INT2ARRAY),
                    crate::pg_catalog::oid::OIDVECTOR => Some(crate::pg_catalog::oid::OIDARRAY),
                    _ => None,
                };
                if let Some(array) = smashed {
                    let format = |t| crate::ddl::util::format_type_for_message(snapshot, t);
                    return Err(crate::error::RawError::new(
                        AnalyzeError::CannotCoerce(format!(
                            "cannot cast type {} to {}",
                            format(array),
                            format(ty)
                        )),
                        None,
                        None,
                    )
                    .finalize_implicit());
                }
                ty = elem;
                last_step = Some((true, target_name.clone()));
            }
            Some(ast::Node::String(s)) => {
                let field = &s.sval;
                let base = snapshot.unwrap_domain(ty);
                let relid = snapshot
                    .get_type(base)
                    .filter(|t| t.typtype == TypType::Composite)
                    .and_then(|t| t.typrelid);
                let Some(relid) = relid else {
                    let t = crate::ddl::util::format_type_for_message(snapshot, ty);
                    return Err(crate::error::RawError::new(
                        AnalyzeError::DatatypeMismatch(format!(
                            "cannot assign to field \"{field}\" of column \"{target_name}\" \
                             because its type {t} is not a composite type"
                        )),
                        None,
                        None,
                    )
                    .finalize_implicit());
                };
                let Some(attr) = snapshot
                    .attributes_of(relid)
                    .iter()
                    .find(|a| &a.attname == field)
                else {
                    let t = crate::ddl::util::format_type_for_message(snapshot, ty);
                    return Err(crate::error::RawError::new(
                        AnalyzeError::UndefinedColumn(format!(
                            "cannot assign to field \"{field}\" of column \"{target_name}\" \
                             because there is no such column in data type {t}"
                        )),
                        None,
                        None,
                    )
                    .finalize_implicit());
                };
                ty = attr.atttypid;
                typmod = snapshot.effective_typmod(attr.atttypid, attr.atttypmod);
                target_name = field.clone();
                last_step = Some((false, target_name.clone()));
                i += 1;
            }
            _ => i += 1,
        }
    }
    Ok(AssignTarget {
        type_oid: ty,
        typmod,
        indirected: !indirection.is_empty(),
        last_step,
        first_step_is_subscript: indirection
            .first()
            .map(|n| matches!(n.as_ref(), Some(ast::Node::AIndices(_)))),
    })
}

impl AssignTarget {
    /// Infer `val` against this target. A plain column uses the regular
    /// assignment goal (`column "x" is of type …`); an indirected target
    /// reports PG's subscript / subfield wording on a coercion failure.
    pub(crate) fn infer_value(
        &self,
        val: Option<&ast::Node>,
        goal: TypeGoal,
        ctx: Ctx<'_>,
        params: &mut ParamCollector,
    ) -> Result<expr::ExprType, AnalyzeError> {
        // `DEFAULT` as the whole value takes the column default, which is
        // trusted to fit the target.
        if is_set_to_default(val) {
            // transformAssignedExpr: DEFAULT can't be assigned into an
            // element or a field (0A000).
            if let Some(subscript) = self.first_step_is_subscript {
                return Err(AnalyzeError::FeatureNotSupported(
                    if subscript {
                        "cannot set an array element to DEFAULT"
                    } else {
                        "cannot set a subfield to DEFAULT"
                    }
                    .into(),
                ));
            }
            return Ok(expr::ExprType::scalar(self.type_oid, false));
        }
        let Some((subscript, name)) = &self.last_step else {
            return expr::infer_expr(val, ctx, params, goal.with_typmod(self.typmod));
        };
        let goal = TypeGoal::assignment(self.type_oid).with_typmod(self.typmod);
        match expr::infer_expr(val, ctx, params, goal) {
            Err(AnalyzeError::TypeMismatch { .. }) => {
                let mut scratch = params.clone();
                let actual = expr::infer_expr(val, ctx, &mut scratch, TypeGoal::NONE)
                    .map(|e| e.type_oid)
                    .unwrap_or(oid::UNKNOWN);
                // PG positions it at the value.
                let span = crate::error::node_location(val).and_then(|loc| {
                    crate::error::SourceSpan::from_node_token(loc)
                        .or_else(|| crate::error::SourceSpan::from_location(loc))
                });
                Err(self.mismatch(*subscript, name, actual, ctx.snapshot, span))
            }
            other => other,
        }
    }

    /// The coercion-failure error for a value of type `actual`, `span`
    /// marking where it comes from.
    pub(crate) fn mismatch_error(
        &self,
        column: &str,
        actual: PgTypeOid,
        snapshot: &PgCatalog,
        span: Option<crate::error::SourceSpan>,
    ) -> AnalyzeError {
        match &self.last_step {
            Some((subscript, name)) => self.mismatch(*subscript, name, actual, snapshot, span),
            None => {
                let expected = crate::ddl::util::format_type_for_message(snapshot, self.type_oid);
                let actual_pg = crate::ddl::util::format_type_for_message(snapshot, actual);
                let err = crate::error::RawError::new(
                    AnalyzeError::DatatypeMismatch(format!(
                        "column \"{column}\" is of type {expected} but expression is of type {actual_pg}"
                    )),
                    span,
                    Some(crate::pgmsg::REWRITE_OR_CAST_HINT.into()),
                )
                .with_primary_label(format!("expected {expected}, found {actual_pg}"));
                crate::pgmsg::with_explicit_cast_note(err, snapshot, actual, self.type_oid)
                    .finalize_implicit()
            }
        }
    }

    fn mismatch(
        &self,
        subscript: bool,
        name: &str,
        actual_oid: PgTypeOid,
        snapshot: &PgCatalog,
        span: Option<crate::error::SourceSpan>,
    ) -> AnalyzeError {
        let expected = crate::ddl::util::format_type_for_message(snapshot, self.type_oid);
        let actual = crate::ddl::util::format_type_for_message(snapshot, actual_oid);
        let msg = if subscript {
            format!(
                "subscripted assignment to \"{name}\" requires type {expected} but expression is of type {actual}"
            )
        } else {
            format!("subfield \"{name}\" is of type {expected} but expression is of type {actual}")
        };
        let err = crate::error::RawError::new(
            AnalyzeError::DatatypeMismatch(msg),
            span,
            Some(crate::pgmsg::REWRITE_OR_CAST_HINT.into()),
        )
        .with_primary_label(format!("expected {expected}, found {actual}"));
        crate::pgmsg::with_explicit_cast_note(err, snapshot, actual_oid, self.type_oid)
            .finalize_implicit()
    }
}

/// The value source of one SET item after multi-assignment expansion.
enum SetValue<'a> {
    /// `col = expr`, or one element of `(a, b) = ROW(x, y)`; and whether
    /// it is a bare `$N` transformed while `$N` was untyped
    /// ([`crate::expr::replay_transform`]).
    Expr(Option<&'a ast::Node>, bool),
    /// Column `n` of `(a, b) = (SELECT …)`.
    SubqueryColumn(Box<RawColumn>),
}

/// The SET list with each `(a, b, …) = ROW(…)` source's elements expanded
/// as PG's `transformMultiAssignRef` transforms it (`transformRowExpr`, whose
/// `transformExpressionList` expands `rel.*` and `(expr).*`): `ROW(v.*)`
/// becomes `ROW(v.x, v.y)` before its elements are counted and assigned in
/// order. Borrowed when no source holds a star.
pub(crate) fn expand_multi_assign_rows<'a>(
    target_list: &'a [Option<ast::Node>],
    ctx: Ctx<'_>,
    params: &ParamCollector,
) -> Result<std::borrow::Cow<'a, [Option<ast::Node>]>, AnalyzeError> {
    let expanded_row = |item: Option<&ast::Node>| {
        let Some(ast::Node::ResTarget(rt)) = item else {
            return Ok(None);
        };
        let Some(ast::Node::MultiAssignRef(mar)) = rt.val.as_ref() else {
            return Ok(None);
        };
        let Some(ast::Node::RowExpr(row)) = mar.source.as_ref() else {
            return Ok(None);
        };
        let std::borrow::Cow::Owned(args) = expr::expand_row_args(&row.args, ctx, params)? else {
            return Ok(None);
        };
        let mar = ast::MultiAssignRef {
            source: Some(ast::Node::RowExpr(NodeBox::new(expr::row_with_args(
                row, args,
            )))),
            colno: mar.colno,
            ncolumns: mar.ncolumns,
        };
        Ok(Some(ast::Node::ResTarget(NodeBox::new(ast::ResTarget {
            name: rt.name.clone(),
            indirection: rt.indirection.clone(),
            val: Some(ast::Node::MultiAssignRef(NodeBox::new(mar))),
            location: rt.location,
        }))))
    };
    let expanded: Vec<Option<ast::Node>> = target_list
        .iter()
        .map(|n| expanded_row(n.as_ref()))
        .collect::<Result<_, AnalyzeError>>()?;
    if expanded.iter().all(Option::is_none) {
        return Ok(std::borrow::Cow::Borrowed(target_list));
    }
    Ok(std::borrow::Cow::Owned(
        target_list
            .iter()
            .zip(expanded)
            .map(|(item, e)| e.map_or_else(|| item.clone(), Some))
            .collect(),
    ))
}

/// Expand `SET (a, b) = (…)` like PG's `transformMultiAssignRef`
/// (parse_expr.c): a `ROW(…)` source contributes its elements, a sub-SELECT
/// its output columns (analyzed once, as a correlated subquery); anything
/// else is 0A000. The counts must agree (42601).
///
/// transformUpdateTargetList transforms every value — a sub-SELECT at its
/// place in the list — then coerces each to its column: the values are
/// replayed in that order ([`crate::expr::TransformReplay`]), so a bare
/// `$N` before a sub-SELECT that types it is still an untyped node.
fn expand_set_items<'a>(
    target_list: &'a [Option<ast::Node>],
    ctx: Ctx<'_>,
    params: &mut ParamCollector,
) -> Result<Vec<(&'a ast::ResTarget, SetValue<'a>)>, AnalyzeError> {
    let mut replay = crate::expr::TransformReplay::new(params);
    let out = expand_set_items_replayed(target_list, ctx, params, &mut replay);
    replay.finish(params);
    out
}

fn expand_set_items_replayed<'a>(
    target_list: &'a [Option<ast::Node>],
    ctx: Ctx<'_>,
    params: &mut ParamCollector,
    replay: &mut crate::expr::TransformReplay,
) -> Result<Vec<(&'a ast::ResTarget, SetValue<'a>)>, AnalyzeError> {
    let mut out = Vec::with_capacity(target_list.len());
    let mut subquery_cols: Vec<RawColumn> = Vec::new();
    for item in target_list {
        let Some(ast::Node::ResTarget(rt)) = item.as_ref() else {
            continue;
        };
        let Some(val_node) = rt.val.as_ref() else {
            continue;
        };
        let val = &rt.val;
        let ast::Node::MultiAssignRef(mar) = val_node else {
            let untyped = replay.item(val.as_ref(), ctx, params);
            out.push((rt.as_ref(), SetValue::Expr(val.as_ref(), untyped)));
            continue;
        };
        let source = mar.source.as_ref();
        let ncolumns = usize::try_from(mar.ncolumns).unwrap_or(0);
        let colno = usize::try_from(mar.colno).unwrap_or(1).max(1);
        let count_mismatch = || {
            crate::error::RawError::new(
                AnalyzeError::SyntaxError(
                    "number of columns does not match number of values".into(),
                ),
                None,
                None,
            )
            .finalize_implicit()
        };
        match source {
            Some(ast::Node::RowExpr(row)) => {
                if row.args.len() != ncolumns {
                    return Err(count_mismatch());
                }
                let elem = &row.args[colno - 1];
                let untyped = replay.item(elem.as_ref(), ctx, params);
                out.push((rt.as_ref(), SetValue::Expr(elem.as_ref(), untyped)));
            }
            Some(ast::Node::SubLink(sl))
                if matches!(sl.subselect.as_ref(), Some(ast::Node::SelectStmt(_))) =>
            {
                if colno == 1 {
                    let Some(ast::Node::SelectStmt(sel)) = sl.subselect.as_ref() else {
                        unreachable!("guarded above");
                    };
                    let (cols, _) = replay.analyze_in_place(params, |params| {
                        crate::grouping::with_clause(Some("UPDATE"), || {
                            analyze_correlated_select(
                                sel,
                                ctx.snapshot,
                                params,
                                ctx.scope,
                                ctx.null_ctx,
                            )
                        })
                    })?;
                    if cols.len() != ncolumns {
                        return Err(count_mismatch());
                    }
                    subquery_cols = cols;
                }
                let mut col = subquery_cols
                    .get(colno - 1)
                    .cloned()
                    .ok_or_else(count_mismatch)?;
                // A sub-SELECT's unknown-typed outputs resolve to text.
                if col.type_oid == oid::UNKNOWN {
                    col.type_oid = oid::TEXT;
                }
                // A scalar sub-SELECT yields NULL when it returns no row.
                col.nullable = true;
                out.push((rt.as_ref(), SetValue::SubqueryColumn(Box::new(col))));
            }
            _ => {
                return Err(crate::error::RawError::new(
                    AnalyzeError::FeatureNotSupported(
                        "source for a multiple-column UPDATE item must be a sub-SELECT or ROW() \
                         expression"
                            .into(),
                    ),
                    None,
                    None,
                )
                .finalize_implicit());
            }
        }
    }
    Ok(out)
}

/// Which statement a SET list belongs to, for the static rejection of
/// `SET not_null_col = NULL` (or `= DEFAULT` when that is NULL).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NullCheck {
    /// No rejection.
    Off,
    /// A plain UPDATE's: a BEFORE ROW trigger replaces the NULL only if
    /// it fires for the SET list (`UPDATE OF`) and the row (`WHEN`).
    Update,
    /// A MERGE ... UPDATE's: any BEFORE ROW UPDATE trigger that is
    /// enabled may replace it.
    MergeUpdate,
}

/// Analyze an UPDATE-style SET list against `table_attrs` — the shared core
/// of UPDATE, ON CONFLICT DO UPDATE and MERGE ... UPDATE (PG's
/// `transformUpdateTargetList`). `null_check` enables the static rejection
/// of `SET not_null_col = NULL` (or `= DEFAULT` when that is NULL). Returns the SET list with its multiple
/// assignments' row elements expanded ([`expand_multi_assign_rows`]), what
/// the later passes over it read.
pub(crate) fn analyze_set_clause<'a>(
    target_list: &'a [Option<ast::Node>],
    table_attrs: &[crate::pg_catalog::PgAttribute],
    table_relname: &str,
    ctx: Ctx<'_>,
    params: &mut ParamCollector,
    null_check: NullCheck,
) -> Result<std::borrow::Cow<'a, [Option<ast::Node>]>, AnalyzeError> {
    let snapshot = ctx.snapshot;
    if let Some(a) = table_attrs.first() {
        crate::pg_catalog::note_write_row(a.attrelid);
    }
    let target_list = expand_multi_assign_rows(target_list, ctx, params)?;
    let items = expand_set_items(&target_list, ctx, params)?;
    // The columns the SET list assigns, and the constants it stores (as a
    // trigger's WHEN reads NEW), for which BEFORE ROW triggers fire.
    let set_columns: Vec<String> = items.iter().map(|(rt, _)| rt.name.clone()).collect();
    let stored: Vec<(&str, Option<crate::nonnull::Literal>)> = items
        .iter()
        .filter_map(|(rt, value)| {
            let tc = table_attrs.iter().find(|c| c.attname == rt.name)?;
            let SetValue::Expr(val, _) = value else {
                return None;
            };
            if !rt.indirection.is_empty() || is_set_to_default(*val) {
                return None;
            }
            if is_sql_null_literal(*val) {
                return Some((rt.name.as_str(), None));
            }
            if snapshot
                .effective_typmod(tc.atttypid, tc.atttypmod)
                .is_some()
            {
                return None;
            }
            let literal = crate::nonnull::literal_for(*val, tc.atttypid, snapshot)?;
            Some((rt.name.as_str(), Some(literal)))
        })
        .collect();
    let new_value = |name: &str| -> Option<Option<crate::nonnull::Literal>> {
        stored
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.clone())
    };
    let firing = match null_check {
        NullCheck::Update => super::written_row::Firing {
            set_columns: Some(&set_columns),
            update_of: true,
            new_value: Some(&new_value),
            ..Default::default()
        },
        _ => super::written_row::Firing {
            set_columns: Some(&set_columns),
            ..Default::default()
        },
    };
    // `(column, indirected)` of every assignment, for the rewriter's
    // `multiple assignments to same column` rule.
    let mut assigned: Vec<(&str, bool)> = Vec::with_capacity(items.len());
    for (rt, value) in items {
        // Same reasoning as analyze_insert: reject unknown columns up front
        // instead of letting the parameter fall back to text via the
        // UNKNOWN path.
        let tc = table_attrs
            .iter()
            .find(|c| c.attname == rt.name)
            .ok_or_else(|| {
                // transformUpdateTargetList looks the name up with
                // `attnameAttNum(…, sysColOK = true)`, so a system column
                // is found — and then refused by transformAssignedExpr.
                if crate::pg_catalog::SYSTEM_COLUMNS
                    .iter()
                    .any(|(n, ..)| *n == rt.name)
                {
                    return crate::pgmsg::cannot_assign_to_system_column(
                        &rt.name,
                        crate::error::SourceSpan::from_node_qname(rt.location),
                    )
                    .finalize_implicit();
                }
                crate::scope::undefined_dml_column_error(
                    &rt.name,
                    table_relname,
                    table_attrs,
                    crate::error::SourceSpan::from_node_qname(rt.location),
                )
            })?;
        let target = assignment_target(tc, &rt.indirection, ctx, params)?;
        assigned.push((tc.attname.as_str(), target.indirected));
        match value {
            SetValue::Expr(val, untyped) => {
                if untyped && let Some(p) = crate::expr::bare_param(val, snapshot) {
                    crate::expr::coerce_untyped_param(p, target.type_oid, snapshot, params)?;
                }
                // Catch `UPDATE … SET not_null_col = NULL` statically — PG
                // raises a runtime `null value in column … violates
                // not-null constraint` error. A NULL stored *inside* the
                // column (`arr[1] = NULL`) is fine.
                // `SET col = DEFAULT` with no default (nor one from its
                // domain) writes NULL too: the same error, with the same
                // trigger and rule caveats.
                if null_check != NullCheck::Off
                    && !target.indirected
                    && (is_sql_null_literal(val)
                        || is_set_to_default(val) && super::dml::null_default(tc, snapshot))
                    && let Some(err) =
                        null_assignment_error(tc, snapshot, table_relname, "assign", firing)
                {
                    return Err(err);
                }
                // `SET col = DEFAULT` writes the column's default.
                if !target.indirected
                    && is_set_to_default(val)
                    && let Some(err) = super::dml::default_fold_error(tc, snapshot)
                {
                    return Err(err);
                }
                super::deferred::record_read(val, ctx.scope);
                if !target.indirected
                    && let Some(err) = crate::typmod::check_literal_assignment(
                        snapshot,
                        tc.atttypid,
                        snapshot.effective_typmod(tc.atttypid, tc.atttypmod),
                        val,
                    )
                {
                    return Err(err);
                }
                let goal = TypeGoal::assignment(target.type_oid).with_source_column(&tc.attname);
                // Attach the target column's reference span so a
                // TypeMismatch surfaces a secondary label at the `col =`
                // site.
                let goal = match crate::error::SourceSpan::from_node_qname(rt.location) {
                    Some(s) => goal.with_source(s),
                    None => goal,
                };
                // EXPR_KIND_UPDATE_SOURCE (also ON CONFLICT and MERGE SET);
                // an aggregate of this level in a sublink of the value is
                // placed here too.
                let value = crate::grouping::with_clause(Some("UPDATE"), || {
                    target.infer_value(val, goal, ctx, params)
                })?;
                note_written(
                    tc.attrelid,
                    &tc.attname,
                    true,
                    target.indirected,
                    val,
                    Some(&value),
                );
                // `coerce_type` leaves a value already of the column's type
                // unchanged: its domain constraints don't run. (A parameter
                // is received through the domain's input function, which
                // checks it anyway.)
                if !target.indirected {
                    crate::privileges::note_column_value(
                        tc.attrelid,
                        &tc.attname,
                        Some(value.type_oid),
                    );
                    if matches!(val.as_ref(), Some(ast::Node::ParamRef(_)))
                        && snapshot
                            .get_type(value.type_oid)
                            .is_some_and(|t| t.typtype == crate::pg_catalog::TypType::Domain)
                    {
                        crate::privileges::note_domain_coercion(value.type_oid);
                    }
                }
                crate::clause::check_no_aggregates_or_windows(val, snapshot, "UPDATE")?;
                check_no_srf_in_clause(val, snapshot, "UPDATE")?;
                if let Some(ast::Node::ParamRef(p)) = val
                    && (!tc.attnotnull || target.indirected)
                {
                    params.infer_nullable(p.number, true);
                }
            }
            SetValue::SubqueryColumn(col) => {
                if col.type_oid != target.type_oid
                    && !crate::coerce::can_coerce(
                        col.type_oid,
                        target.type_oid,
                        crate::coerce::CoercionContext::Assignment,
                        snapshot,
                    )
                {
                    // The subquery's column has no node of its own: mark
                    // the column it is assigned to.
                    return Err(target.mismatch_error(
                        &tc.attname,
                        col.type_oid,
                        snapshot,
                        crate::error::SourceSpan::from_node_qname(rt.location),
                    ));
                }
                if !target.indirected {
                    crate::privileges::note_column_value(
                        tc.attrelid,
                        &tc.attname,
                        Some(col.type_oid),
                    );
                }
                let value = expr::ExprType {
                    typmod: col.typmod,
                    ..expr::ExprType::scalar(col.type_oid, col.nullable)
                };
                note_written(
                    tc.attrelid,
                    &tc.attname,
                    true,
                    target.indirected,
                    None,
                    Some(&value),
                );
            }
        }
    }
    // PG's rewriter (`process_matched_tle`) merges several indirected
    // assignments to one column but rejects any repeat involving a plain
    // assignment.
    for (i, (name, indirected)) in assigned.iter().enumerate() {
        if let Some((_, prev_indirected)) = assigned[..i].iter().find(|(n, _)| n == name)
            && !(*indirected && *prev_indirected)
        {
            return Err(crate::error::RawError::new(
                AnalyzeError::SyntaxError(format!(
                    "multiple assignments to same column \"{name}\""
                )),
                None,
                None,
            )
            .finalize_implicit());
        }
    }
    Ok(target_list)
}

/// PG's `checkInsertTargets`: a column may be named more than once only
/// when every occurrence assigns *into* it (`arr[1], arr[2]`) — 42701
/// `column "x" specified more than once` otherwise.
pub(crate) fn check_insert_target_duplicates(
    cols: &[Option<ast::Node>],
) -> Result<(), AnalyzeError> {
    let mut whole: Vec<&str> = Vec::new();
    let mut partial: Vec<&str> = Vec::new();
    for n in cols {
        let Some(ast::Node::ResTarget(rt)) = n.as_ref() else {
            continue;
        };
        let name = rt.name.as_str();
        let dup = if rt.indirection.is_empty() {
            let d = whole.contains(&name) || partial.contains(&name);
            whole.push(name);
            d
        } else {
            let d = whole.contains(&name);
            partial.push(name);
            d
        };
        if dup {
            return Err(crate::error::RawError::new(
                AnalyzeError::DuplicateColumn(format!(
                    "column \"{name}\" specified more than once"
                )),
                crate::error::SourceSpan::from_node_qname(rt.location),
                None,
            )
            .finalize_implicit());
        }
    }
    Ok(())
}
