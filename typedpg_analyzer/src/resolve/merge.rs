use std::cell::Cell;
use typedpg_pg_query::{NodeBox, ast};

use super::*;

// ──────────────────────────────────────────────────────────────────────────────
// MERGE (PG 15+)
// ──────────────────────────────────────────────────────────────────────────────

thread_local! {
    /// Depth of MERGE RETURNING lists currently being analyzed. PG's
    /// `transformMergeSupportFunc` accepts `merge_action()` when the current
    /// parse state — or any parent, so sublinks count — is
    /// `EXPR_KIND_MERGE_RETURNING`; this is that dynamic extent.
    static MERGE_RETURNING_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// `merge_action()` (PG 17): `text NOT NULL` inside a MERGE RETURNING list
/// (directly or in a sublink there), 42601 everywhere else.
pub(crate) fn infer_merge_support_func(
    f: &ast::MergeSupportFunc,
) -> Result<expr::ExprType, AnalyzeError> {
    if MERGE_RETURNING_DEPTH.with(Cell::get) == 0 {
        return Err(crate::error::RawError::new(
            AnalyzeError::SyntaxError(
                "MERGE_ACTION() can only be used in the RETURNING list of a MERGE command".into(),
            ),
            crate::error::SourceSpan::from_node_qname(f.location),
            None,
        )
        .finalize_implicit());
    }
    Ok(expr::ExprType::scalar(oid::TEXT, false))
}

pub(crate) fn analyze_merge(
    merge: &ast::MergeStmt,
    snapshot: &PgCatalog,
    params: &mut ParamCollector,
) -> AnalyzeResult {
    analyze_merge_with_outer_ctes(merge, snapshot, params, &HashMap::new())
}

/// MERGE, mirroring `transformMergeStmt` (parse_merge.c): the source is a
/// FROM item joined to the target; the ON condition sees both; each WHEN
/// clause sees only the relations `setNamespaceForMergeWhen` leaves visible
/// (MATCHED: both; NOT MATCHED [BY TARGET]: the source; NOT MATCHED BY
/// SOURCE: the target), and RETURNING (PG 17) sees both — source first, as
/// in `*` expansion.
pub(crate) fn analyze_merge_with_outer_ctes(
    merge: &ast::MergeStmt,
    snapshot: &PgCatalog,
    params: &mut ParamCollector,
    outer_ctes: &HashMap<String, Vec<ScopeColumn>>,
) -> AnalyzeResult {
    let _level = QueryLevel::enter();
    let relation = merge
        .relation
        .as_ref()
        .ok_or_else(|| AnalyzeError::Unsupported("MERGE without relation".into()))?;
    super::from::check_rangevar_catalog(relation)?;

    // Process the optional `WITH` clause first (CTEs visible to source +
    // ON + every WHEN branch) — transformMergeStmt does it before anything
    // else.
    let mut cte_scopes: HashMap<String, Vec<ScopeColumn>> = outer_ctes.clone();
    if let Some(with) = &merge.with_clause {
        if with.recursive {
            return Err(crate::pgmsg::merge_with_recursive().finalize_implicit());
        }
        let owner = typedpg_pg_query::NodeRef::MergeStmt(merge);
        cte_scopes = super::cte::with_statement_owner(with, owner, snapshot, || {
            analyze_with_clause(with, snapshot, params, &cte_scopes, &[])
        })?;
    }

    check_unreachable_when_clauses(&merge.merge_when_clauses)?;

    let table = snapshot
        .resolve_table(
            if relation.schemaname.is_empty() {
                None
            } else {
                Some(&relation.schemaname)
            },
            &relation.relname,
        )
        .ok_or_else(|| {
            crate::scope::undefined_table_error(
                snapshot,
                if relation.schemaname.is_empty() {
                    None
                } else {
                    Some(relation.schemaname.as_str())
                },
                &relation.relname,
                crate::error::SourceSpan::from_node_qname(relation.location),
            )
        })?;
    crate::scope::check_relation_opens(table)?;
    crate::pg_catalog::note_target_relation(relation, table.oid);
    if !matches!(
        table.relkind,
        crate::pg_catalog::RelKind::Table
            | crate::pg_catalog::RelKind::Partitioned
            | crate::pg_catalog::RelKind::View
    ) {
        return Err(
            crate::pgmsg::merge_on_relation_kind(&table.relname, table.relkind).finalize_implicit(),
        );
    }

    let table_oid = table.oid;
    let table_relname = table.relname.clone();
    let table_nsname = snapshot
        .namespace_name(table.relnamespace)
        .map(str::to_owned)
        .unwrap_or_default();
    let table_attrs = snapshot.attributes_of(table_oid).to_vec();
    let target_alias = relation
        .alias
        .as_ref()
        .map(|a| a.aliasname.as_str())
        .unwrap_or(&relation.relname)
        .to_owned();
    let target_qn = crate::qualified_name::QualifiedName::new(&table_nsname, &table_relname);

    // The target alone, and the source's FROM item alone.
    let mut target_scope = Scope {
        ctes: cte_scopes.clone(),
        ..Scope::default()
    };
    target_scope.add_dml_target(snapshot, &target_alias, target_qn.clone(), &table_attrs);
    let events: Vec<DmlEvent> = merge
        .merge_when_clauses
        .iter()
        .filter_map(|n| match n.as_ref() {
            Some(ast::Node::MergeWhenClause(w)) => match w.command_type {
                CmdType::CmdInsert => Some(DmlEvent::Insert),
                CmdType::CmdUpdate => Some(DmlEvent::Update),
                CmdType::CmdDelete => Some(DmlEvent::Delete),
                _ => None,
            },
            _ => None,
        })
        .collect();
    // The values its actions write, until it is analyzed.
    let _write = crate::pg_catalog::note_write_statement(
        crate::condition::WriteCommand::Merge,
        table_oid,
        || super::dml::write_base(snapshot, table_oid, &events, true),
    );
    // A DELETE action through an automatically updatable view deletes the
    // base table's rows.
    if events.contains(&DmlEvent::Delete) {
        crate::pg_catalog::note_delete_base(table_oid, || {
            super::dml::write_base(snapshot, table_oid, &events, true).map(|b| b.relid)
        });
    }
    note_merge_privileges(merge, table_oid, &table_attrs);
    let mut source_scope = Scope {
        ctes: cte_scopes.clone(),
        ..Scope::default()
    };
    let mut null_ctx = NullabilityContext::default();
    // The target is in the range table (setTargetTable) but not yet in the
    // namespace while the source is transformed: a reference to it from
    // inside the source is `invalid reference to FROM-clause entry`.
    source_scope.shadowed_sources = target_scope.sources.clone();
    let target_entries = source_scope.shadowed_sources.len();
    if let source_relation @ Some(_) = &merge.source_relation {
        // transform_MERGE_to_join: the source is null-extended only for a
        // NOT MATCHED BY SOURCE action (a LEFT or FULL join).
        let kept = !merge.merge_when_clauses.iter().any(|w| {
            matches!(w.as_ref(), Some(ast::Node::MergeWhenClause(w))
                if w.match_kind == ast::MergeMatchKind::MergeWhenNotMatchedBySource)
        });
        let _plan = crate::expr::plan_fold::PlanLevel::enter_merge_source(source_relation);
        super::from::with_rows_kept(kept, || {
            process_from_item(
                source_relation.as_ref(),
                &mut source_scope,
                &mut null_ctx,
                snapshot,
                &cte_scopes,
                params,
            )
        })?;
        // transformMergeStmt: the target and the source RTE may not share a
        // name (a dedicated checkNameSpaceConflicts, 42712).
        if from_item_refname(source_relation.as_ref()).as_deref() == Some(target_alias.as_str()) {
            return Err(crate::pgmsg::merge_name_specified_twice(&target_alias).finalize_implicit());
        }
    }
    source_scope.shadowed_sources.drain(..target_entries);

    // Both relations: the ON condition and WHEN MATCHED arms.
    let mut both = source_scope.clone();
    both.sources.extend(target_scope.sources.iter().cloned());
    // Each one-sided arm keeps the other relation as a shadowed entry, so a
    // qualified reference to it reports PG's `invalid reference to
    // FROM-clause entry for table "x"`.
    let mut target_only = target_scope.clone();
    target_only
        .shadowed_sources
        .extend(source_scope.sources.iter().cloned());
    let mut source_only = source_scope.clone();
    source_only
        .shadowed_sources
        .extend(target_scope.sources.iter().cloned());

    let on_log = crate::nonnull::StrictLog::default();
    if let join_condition @ Some(_) = &merge.join_condition {
        // transformMergeStmt transforms the ON condition as
        // EXPR_KIND_JOIN_ON but never coerces it to boolean (unlike a
        // join's `transformJoinOnClause`): PostgreSQL 18 accepts any type
        // there, and the executor reads the datum as a boolean.
        expr::infer_expr(
            join_condition.as_ref(),
            expr::Ctx::new(&both, &null_ctx, snapshot).logging_strictness(&on_log),
            params,
            TypeGoal::NONE,
        )?;
        // transformMergeStmt analyzes it as EXPR_KIND_JOIN_ON.
        crate::clause::check_no_aggregates_or_windows(
            join_condition.as_ref(),
            snapshot,
            "JOIN conditions",
        )?;
        check_no_srf_in_clause(join_condition.as_ref(), snapshot, "JOIN conditions")?;
    }

    // Rows inserted or updated through a view are not the view's rows.
    let events: Vec<DmlEvent> = merge
        .merge_when_clauses
        .iter()
        .filter_map(|n| match n.as_ref() {
            Some(ast::Node::MergeWhenClause(w)) => match w.command_type {
                CmdType::CmdInsert => Some(DmlEvent::Insert),
                CmdType::CmdUpdate => Some(DmlEvent::Update),
                CmdType::CmdDelete => Some(DmlEvent::Delete),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let ret_scope = super::dml::with_written_target(
        &both,
        &target_alias,
        snapshot,
        table_oid,
        &table_attrs,
        &events,
    );
    // transformMergeStmt transforms RETURNING before the WHEN clauses: the
    // first of them to type a `$N` fixes its type.
    MERGE_RETURNING_DEPTH.with(|d| d.set(d.get() + 1));
    let typed = super::returning::type_returning_params(
        merge.returning_clause.as_deref(),
        &target_alias,
        expr::Ctx::new(&ret_scope, &null_ctx, snapshot),
        params,
    );
    MERGE_RETURNING_DEPTH.with(|d| d.set(d.get() - 1));
    typed?;

    let mut source_may_be_null = false;
    let mut rows = ReturningRows::default();
    // What each WHEN clause's condition proves, where its action runs.
    let mut when_facts: Vec<crate::nonnull::Facts> = Vec::new();
    // The WHEN clauses with their UPDATE SET lists expanded, when one was.
    let mut expanded_whens: Option<Vec<Option<ast::Node>>> = None;
    for (i, when_node) in merge.merge_when_clauses.iter().enumerate() {
        if let Some(ast::Node::MergeWhenClause(when)) = when_node.as_ref() {
            // An INSERT action returns a row with no old version, a DELETE
            // action one with no new version.
            match when.command_type {
                CmdType::CmdInsert => rows.old_may_be_null = true,
                CmdType::CmdDelete => rows.new_may_be_null = true,
                _ => {}
            }
            let when_scope = match when.match_kind {
                ast::MergeMatchKind::MergeWhenNotMatchedBySource => {
                    // Rows of the target without a source match: the source
                    // side is NULL wherever such an action returns a row.
                    source_may_be_null |= when.command_type != CmdType::CmdNothing;
                    &target_only
                }
                ast::MergeMatchKind::MergeWhenNotMatchedByTarget => &source_only,
                _ => &both,
            };
            let log = crate::nonnull::StrictLog::default();
            let set_list = walk_merge_when_clause(
                when,
                expr::Ctx::new(when_scope, &null_ctx, snapshot),
                &log,
                params,
                &table_attrs,
                &table_relname,
            )?;
            if let Some(target_list) = set_list {
                let whens = expanded_whens.get_or_insert_with(|| merge.merge_when_clauses.clone());
                whens[i] = Some(ast::Node::MergeWhenClause(NodeBox::new(
                    ast::MergeWhenClause {
                        match_kind: when.match_kind,
                        command_type: when.command_type,
                        r#override: when.r#override,
                        condition: when.condition.clone(),
                        target_list,
                        values: when.values.clone(),
                    },
                )));
            }
            when_facts.push(match &when.condition {
                c @ Some(_) => {
                    crate::nonnull::nonnullable(c.as_ref(), true, when_scope, &log, snapshot)
                        .restricted_to(&crate::nonnull::own_aliases(when_scope))
                }
                None => crate::nonnull::Facts::default(),
            });
        }
    }
    // What follows reads the SET lists as expanded.
    let whens = expanded_whens
        .as_deref()
        .unwrap_or(&merge.merge_when_clauses);

    // RETURNING sees the source and the target (plus the OLD / NEW rows).
    // The target columns are the inserted / updated / deleted row, so they
    // keep their base nullability; the source is NULL for NOT MATCHED BY
    // SOURCE actions.
    let mut ret_null_ctx = null_ctx.clone();
    if source_may_be_null {
        ret_null_ctx.mark_all_nullable(&nullability::collect_aliases(&source_scope.sources));
    }
    if has_returning(merge.returning_clause.as_deref())
        && let Some(wt) = WriteTarget::resolve(snapshot, table_oid)
    {
        let on_facts = if merge.join_condition.is_some() {
            crate::nonnull::nonnullable(
                merge.join_condition.as_ref(),
                true,
                &both,
                &on_log,
                snapshot,
            )
            .restricted_to(&crate::nonnull::own_aliases(&both))
        } else {
            Default::default()
        };
        let arms = MergeArms {
            whens,
            wt: &wt,
            target_alias: &target_alias,
            table_attrs: &table_attrs,
            both: &both,
            source_only: &source_only,
            null_ctx: &null_ctx,
            on_facts: &on_facts,
            when_facts: &when_facts,
            snapshot,
        };
        let known = arms.returned(params);
        prove_columns(&mut ret_null_ctx, &target_alias, &known.target);
        rows.old_proven.extend(known.old);
        rows.new_proven.extend(known.new);
        if !source_may_be_null {
            let source_aliases = crate::nonnull::own_aliases(&source_scope);
            let facts = known
                .source
                .iter()
                .filter(|(a, _)| source_aliases.contains(a))
                .fold(crate::nonnull::Facts::default(), |acc, (a, c)| {
                    acc.union(crate::nonnull::Facts::column(a, c))
                });
            if !facts.is_empty() {
                ret_null_ctx.add_where_facts(facts);
            }
        }
    }
    MERGE_RETURNING_DEPTH.with(|d| d.set(d.get() + 1));
    let columns = resolve_returning(
        merge.returning_clause.as_deref(),
        &target_alias,
        rows,
        expr::Ctx::new(&ret_scope, &ret_null_ctx, snapshot),
        params,
    );
    MERGE_RETURNING_DEPTH.with(|d| d.set(d.get() - 1));
    let columns = columns?;

    let mut actions = Vec::new();
    for when_node in whens {
        let Some(ast::Node::MergeWhenClause(when)) = when_node.as_ref() else {
            continue;
        };
        actions.push(match when.command_type {
            CmdType::CmdInsert => {
                // `INSERT (cols) VALUES (…)`, or the leading columns.
                // Each target column, and whether it assigns into the column.
                let names: Vec<(String, bool)> = if when.target_list.is_empty() {
                    table_attrs
                        .iter()
                        .take(when.values.len())
                        .map(|a| (a.attname.clone(), false))
                        .collect()
                } else {
                    when.target_list
                        .iter()
                        .filter_map(|t| match t.as_ref() {
                            Some(ast::Node::ResTarget(rt)) => {
                                Some((rt.name.clone(), !rt.indirection.is_empty()))
                            }
                            _ => None,
                        })
                        .collect()
                };
                Action {
                    event: Some(DmlEvent::Insert),
                    assigns: names
                        .into_iter()
                        .zip(&when.values)
                        .map(|((column, indirected), v)| Assign {
                            column,
                            default: !indirected && is_set_to_default(v.as_ref()),
                            null: !indirected && is_sql_null_literal(v.as_ref()),
                            indirected,
                        })
                        .collect(),
                    overriding: Overriding::from_kind(when.r#override),
                }
            }
            CmdType::CmdUpdate => Action {
                event: Some(DmlEvent::Update),
                assigns: set_list_assigns(&when.target_list),
                overriding: Overriding::NotSet,
            },
            CmdType::CmdDelete => Action {
                event: Some(DmlEvent::Delete),
                assigns: Vec::new(),
                overriding: Overriding::NotSet,
            },
            _ => Action {
                event: None,
                assigns: Vec::new(),
                overriding: Overriding::NotSet,
            },
        });
    }
    let rw = Rewrite {
        merge: true,
        listed: actions
            .iter()
            .flat_map(|a| a.assigns.iter().map(|x| x.column.clone()))
            .collect(),
        actions,
        on_conflict: None,
        returning: has_returning(merge.returning_clause.as_deref()),
        row_error: None,
    };
    check_rewrite(snapshot, table_oid, &rw)?;
    // transform_MERGE_to_join: NOT MATCHED [BY TARGET] and NOT MATCHED BY
    // SOURCE actions join the target and the source with a FULL JOIN on
    // the ON condition, which no qual reduces — and which the planner
    // fails to build when no merge or hash join can use its clauses
    // (`populate_joinrel_with_paths`, see `full_join`).
    let has = |kind: ast::MergeMatchKind| {
        merge.merge_when_clauses.iter().any(
            |w| matches!(w.as_ref(), Some(ast::Node::MergeWhenClause(w)) if w.match_kind == kind),
        )
    };
    if expr::plan_time_checks()
        && has(ast::MergeMatchKind::MergeWhenNotMatchedBySource)
        && has(ast::MergeMatchKind::MergeWhenNotMatchedByTarget)
        && super::full_join::on_clause_unplannable(
            merge.join_condition.as_ref(),
            expr::Ctx::new(&both, &null_ctx, snapshot),
            &on_log,
            &target_scope
                .sources
                .iter()
                .map(|s| s.alias.clone())
                .collect(),
            &source_scope
                .sources
                .iter()
                .map(|s| s.alias.clone())
                .collect(),
        )
        && !(super::full_join::item_may_be_dummy(
            merge.relation.clone().map(ast::Node::RangeVar).as_ref(),
            snapshot,
        ) && super::full_join::item_may_be_dummy(merge.source_relation.as_ref(), snapshot))
        && let Some(e) = expr::plan_time_error(
            crate::error::node_location(merge.join_condition.as_ref()),
            super::select::full_join_unplannable_error(),
        )
    {
        return Err(e);
    }
    Ok((columns, None))
}

/// Returns an UPDATE action's SET list when [`analyze_set_clause`] expanded
/// it.
fn walk_merge_when_clause(
    when: &ast::MergeWhenClause,
    ctx: Ctx<'_>,
    log: &crate::nonnull::StrictLog,
    params: &mut ParamCollector,
    table_attrs: &[crate::pg_catalog::PgAttribute],
    table_relname: &str,
) -> Result<Option<Vec<Option<ast::Node>>>, AnalyzeError> {
    if let condition @ Some(_) = &when.condition {
        check_no_system_columns(condition.as_ref(), ctx.scope)?;
        // transformMergeStmt: transformWhereClause(…, EXPR_KIND_MERGE_WHEN,
        // "WHEN").
        crate::clause::coerce_clause_expr(
            condition.as_ref(),
            ctx.logging_strictness(log),
            params,
            crate::clause::ClauseKind::MergeWhen,
        )?;
        check_no_srf_in_clause(condition.as_ref(), ctx.snapshot, "MERGE WHEN conditions")?;
    }

    let cmd = when.command_type;
    match cmd {
        CmdType::CmdUpdate => merge_when_update(when, ctx, params, table_attrs, table_relname),
        CmdType::CmdInsert => {
            merge_when_insert(when, ctx, params, table_attrs, table_relname).map(|()| None)
        }
        CmdType::CmdDelete | CmdType::CmdNothing => {
            // No target / value expressions to walk beyond the optional
            // `AND condition` already handled above.
            Ok(None)
        }
        _ => Err(AnalyzeError::Unsupported(format!(
            "typedpg does not support the MERGE action {} yet",
            cmd.c_name()
        ))),
    }
}

/// scanNSItemForColumn under EXPR_KIND_MERGE_WHEN: a WHEN condition may
/// not read a relation's system column but `tableoid` (42P10). A sub-select
/// is a query level of its own, where they are allowed.
fn check_no_system_columns(
    condition: Option<&ast::Node>,
    scope: &Scope,
) -> Result<(), AnalyzeError> {
    let mut found: Option<(&str, i32)> = None;
    visit_same_level(condition, &mut |n| {
        let Some(ast::Node::ColumnRef(cr)) = n else {
            return;
        };
        if found.is_some() {
            return;
        }
        let names: Vec<&str> = cr
            .fields
            .iter()
            .map_while(|f| match f.as_ref() {
                Some(ast::Node::String(s)) => Some(s.sval.as_str()),
                _ => None,
            })
            .collect();
        if names.len() != cr.fields.len() {
            return;
        }
        let (table, column) = match names.as_slice() {
            [column] => (None, *column),
            [.., table, column] => (Some(*table), *column),
            [] => return,
        };
        if column != "tableoid"
            && let Ok(col) = scope.resolve_column(table, column, None)
            && scope.is_system_column(col)
        {
            found = Some((column, cr.location));
        }
    });
    match found {
        Some((column, location)) => Err(crate::pgmsg::merge_when_system_column(
            column,
            crate::error::SourceSpan::from_node_qname(location),
        )
        .finalize_implicit()),
        None => Ok(()),
    }
}

/// `WHEN MATCHED THEN UPDATE SET col = expr [, …]` — the shared UPDATE
/// SET analysis against the target table. Returns the SET list when it
/// expanded it.
fn merge_when_update(
    when: &ast::MergeWhenClause,
    ctx: Ctx<'_>,
    params: &mut ParamCollector,
    table_attrs: &[crate::pg_catalog::PgAttribute],
    table_relname: &str,
) -> Result<Option<Vec<Option<ast::Node>>>, AnalyzeError> {
    let set_list = analyze_set_clause(
        &when.target_list,
        table_attrs,
        table_relname,
        ctx,
        params,
        super::assign::NullCheck::MergeUpdate,
    )?;
    Ok(match set_list {
        std::borrow::Cow::Borrowed(_) => None,
        std::borrow::Cow::Owned(list) => Some(list),
    })
}

/// `WHEN NOT MATCHED THEN INSERT (cols…) VALUES (vals…)` — `target_list` holds
/// the column names (each a `ResTarget` with `name`), `values` holds the
/// parallel value expressions. An empty `target_list` implies the full
/// attribute list.
fn merge_when_insert(
    when: &ast::MergeWhenClause,
    ctx: Ctx<'_>,
    params: &mut ParamCollector,
    table_attrs: &[crate::pg_catalog::PgAttribute],
    table_relname: &str,
) -> Result<(), AnalyzeError> {
    let snapshot = ctx.snapshot;
    if let Some(a) = table_attrs.first() {
        crate::pg_catalog::note_write_row(a.attrelid);
    }
    let res_targets: Vec<&ast::ResTarget> = when
        .target_list
        .iter()
        .filter_map(|n| match n.as_ref()? {
            ast::Node::ResTarget(rt) if !rt.name.is_empty() => Some(rt.as_ref()),
            _ => None,
        })
        .collect();
    let target_attrs: Vec<&crate::pg_catalog::PgAttribute> = if res_targets.is_empty() {
        table_attrs.iter().collect()
    } else {
        res_targets
            .iter()
            .map(|rt| {
                table_attrs
                    .iter()
                    .find(|c| c.attname == rt.name)
                    .ok_or_else(|| {
                        crate::scope::undefined_dml_column_error(
                            &rt.name,
                            table_relname,
                            table_attrs,
                            crate::error::SourceSpan::from_node_qname(rt.location),
                        )
                    })
            })
            .collect::<Result<_, _>>()?
    };
    // transformMergeStmt runs checkInsertTargets over the action's column
    // list, as transformInsertStmt does.
    super::assign::check_insert_target_duplicates(&when.target_list)?;
    // OVERRIDING USER VALUE discards the values given for identity columns.
    let discards = |c: &crate::pg_catalog::PgAttribute| {
        Overriding::from_kind(when.r#override) == Overriding::UserValue && c.attidentity.is_some()
    };
    // The row is transformed whole, then coerced to its columns
    // (transformInsertRow), as in a plain INSERT.
    let untyped = expr::replay_transform(
        &when.values.iter().map(Option::as_ref).collect::<Vec<_>>(),
        ctx,
        params,
    );
    // ExecMergeNotMatched inserts through ExecInsert: a row for a
    // partitioned target is routed first, and checked in (and named after)
    // its partition.
    let value_of = |name: &str| -> Option<Option<&ast::Node>> {
        let c = table_attrs.iter().find(|c| c.attname == name)?;
        match target_attrs.iter().position(|t| t.attname == name) {
            Some(i)
                if res_targets
                    .get(i)
                    .is_some_and(|rt| !rt.indirection.is_empty())
                    || discards(c) =>
            {
                None
            }
            Some(i) => {
                let v = when.values.get(i)?;
                if is_set_to_default(v.as_ref()) {
                    null_default(c, snapshot).then_some(None)
                } else {
                    Some((!is_sql_null_literal(v.as_ref())).then_some(v.as_ref()?))
                }
            }
            None => null_default(c, snapshot).then_some(None),
        }
    };
    // The partition the row lands in, when known, else the target.
    let lands_in = table_attrs
        .first()
        .and_then(|a| {
            let leaf =
                crate::ddl::tables::partbound::route_row(snapshot, a.attrelid, &value_of).leaf()?;
            Some((leaf, snapshot.pg_class.get(&leaf)?.relname.clone()))
        })
        .or_else(|| {
            let rel = table_attrs.first()?.attrelid;
            Some((rel, table_relname.to_owned()))
        });
    // The columns the action leaves to their default — omitted, or
    // `DEFAULT` — are written their default (see `analyze_insert`).
    for c in table_attrs.iter().filter(|c| c.attnum > 0) {
        let defaulted = match target_attrs.iter().position(|t| t.attnum == c.attnum) {
            None => true,
            Some(i) => when
                .values
                .get(i)
                .is_none_or(|n| is_set_to_default(n.as_ref())),
        };
        if defaulted && let Some(err) = super::dml::default_fold_error(c, snapshot) {
            return Err(err);
        }
    }
    for (i, val) in when.values.iter().enumerate() {
        let target_col = target_attrs.get(i).copied();
        // The column, or the element / field an indirected target (`arr[1]`,
        // `p.x`) stores the value into.
        let target = match target_col {
            Some(tc) => {
                let indirection = res_targets
                    .get(i)
                    .map_or(&[][..], |rt| rt.indirection.as_slice());
                Some(assignment_target(tc, indirection, ctx, params)?)
            }
            None => None,
        };
        if untyped[i]
            && let Some(p) = expr::bare_param(val.as_ref(), snapshot)
            && let Some(t) = &target
        {
            expr::coerce_untyped_param(p, t.type_oid, snapshot, params)?;
        }
        let indirected = target.as_ref().is_some_and(|t| t.indirected);
        if let Some(tc) = target_col
            && !indirected
        {
            if is_sql_null_literal(val.as_ref())
                && !discards(tc)
                && let Some(err) = match &lands_in {
                    Some(lands_in) => super::dml::insert_null_error(tc, snapshot, lands_in, None),
                    None => null_assignment_error(
                        tc,
                        snapshot,
                        table_relname,
                        "insert",
                        super::written_row::Firing::default(),
                    ),
                }
            {
                return Err(err);
            }
            super::deferred::record_read(val.as_ref(), ctx.scope);
            if !discards(tc)
                && let Some(err) = crate::typmod::check_literal_assignment(
                    snapshot,
                    tc.atttypid,
                    snapshot.effective_typmod(tc.atttypid, tc.atttypmod),
                    val.as_ref(),
                )
            {
                return Err(err);
            }
        }
        // transformInsertRow → transformAssignedExpr: a failed coercion
        // names the target column, exactly like a plain INSERT.
        match (target_col, &target) {
            (Some(tc), Some(t)) => {
                let goal = TypeGoal::assignment(t.type_oid).with_source_column(&tc.attname);
                let value = t.infer_value(val.as_ref(), goal, ctx, params)?;
                if !discards(tc) {
                    note_written(
                        tc.attrelid,
                        &tc.attname,
                        false,
                        t.indirected,
                        val.as_ref(),
                        Some(&value),
                    );
                }
            }
            _ if is_set_to_default(val.as_ref()) => {}
            _ => {
                expr::infer_expr(val.as_ref(), ctx, params, TypeGoal::NONE)?;
            }
        }
        if !is_set_to_default(val.as_ref()) {
            // EXPR_KIND_VALUES_SINGLE.
            crate::clause::check_no_aggregates_or_windows(val.as_ref(), snapshot, "VALUES")?;
        }
        if let Some(ast::Node::ParamRef(p)) = val.as_ref()
            && let Some(tc) = target_col
            && (!tc.attnotnull || indirected || discards(tc))
        {
            params.infer_nullable(p.number, true);
        }
    }
    // transformInsertRow, after the values are transformed: more values
    // than target columns is always an error, fewer only with an explicit
    // column list (`INSERT DEFAULT VALUES` has no values at all).
    if !when.values.is_empty() {
        if when.values.len() > target_attrs.len() {
            return Err(crate::pgmsg::insert_more_expressions_than_targets(
                target_attrs.len(),
                when.values.len(),
                when.values
                    .get(target_attrs.len())
                    .and_then(|n| crate::error::expr_span(n.as_ref())),
            )
            .finalize_implicit());
        }
        if !res_targets.is_empty() && when.values.len() < target_attrs.len() {
            return Err(crate::pgmsg::insert_more_targets_than_expressions(
                target_attrs.len(),
                when.values.len(),
                res_targets
                    .get(when.values.len())
                    .and_then(|rt| crate::error::SourceSpan::from_node_qname(rt.location)),
            )
            .finalize_implicit());
        }
    }
    Ok(())
}

/// transformMergeStmt's first pass over the WHEN clauses: once a match kind
/// has an unconditional clause, a later clause of the same kind can never
/// run (42601).
fn check_unreachable_when_clauses(clauses: &[Option<ast::Node>]) -> Result<(), AnalyzeError> {
    let mut terminal: Vec<ast::MergeMatchKind> = Vec::new();
    for n in clauses {
        let Some(ast::Node::MergeWhenClause(when)) = n.as_ref() else {
            continue;
        };
        if terminal.contains(&when.match_kind) {
            return Err(crate::pgmsg::merge_unreachable_when_clause().finalize_implicit());
        }
        if when.condition.is_none() {
            terminal.push(when.match_kind);
        }
    }
    Ok(())
}

/// The name a FROM item's range-table entry is known by (its `eref`
/// alias): the alias when given, else the relation / CTE name, the first
/// function's name, `json_table`, or PG's `unnamed_subquery` /
/// `unnamed_join` placeholders.
fn from_item_refname(item: Option<&ast::Node>) -> Option<String> {
    let alias = |a: Option<&ast::Alias>| a.map(|a| a.aliasname.clone());
    match item? {
        ast::Node::RangeVar(rv) => alias(rv.alias.as_deref()).or_else(|| Some(rv.relname.clone())),
        ast::Node::RangeSubselect(rs) => {
            alias(rs.alias.as_deref()).or_else(|| Some("unnamed_subquery".into()))
        }
        ast::Node::JoinExpr(j) => alias(j.alias.as_deref()).or_else(|| Some("unnamed_join".into())),
        ast::Node::RangeFunction(rf) => alias(rf.alias.as_deref()).or_else(|| {
            let Some(ast::Node::List(pair)) = rf.functions.first()?.as_ref() else {
                return None;
            };
            match pair.items.first()?.as_ref()? {
                ast::Node::FuncCall(fc) => expr::extract_string_fields(&fc.funcname).pop(),
                _ => None,
            }
        }),
        ast::Node::JsonTable(jt) => {
            alias(jt.alias.as_deref()).or_else(|| Some("json_table".into()))
        }
        ast::Node::RangeTableSample(ts) => from_item_refname(ts.relation.as_ref()),
        _ => None,
    }
}

/// What MERGE RETURNING knows of the rows its actions return: one row per
/// executed INSERT / UPDATE / DELETE action (ExecMergeMatched /
/// ExecMergeNotMatched), each where its WHEN condition — and, for a
/// MATCHED one, the ON condition — held. What is known of every returned
/// row is what every action that returns one knows.
struct MergeArms<'a> {
    /// The WHEN clauses, their SET lists expanded.
    whens: &'a [Option<ast::Node>],
    wt: &'a WriteTarget,
    target_alias: &'a str,
    table_attrs: &'a [crate::pg_catalog::PgAttribute],
    both: &'a Scope,
    source_only: &'a Scope,
    null_ctx: &'a NullabilityContext,
    on_facts: &'a crate::nonnull::Facts,
    when_facts: &'a [crate::nonnull::Facts],
    snapshot: &'a PgCatalog,
}

/// What every row a MERGE returns is known to hold.
#[derive(Default)]
struct MergeKnown {
    /// The target columns (the new row, a DELETE's old one) proven
    /// non-NULL.
    target: std::collections::HashSet<String>,
    /// OLD's and NEW's, over the actions that have one.
    old: std::collections::HashSet<String>,
    new: std::collections::HashSet<String>,
    /// The source columns proven non-NULL.
    source: std::collections::HashSet<(String, String)>,
}

impl MergeArms<'_> {
    fn returned(&self, params: &mut ParamCollector) -> MergeKnown {
        type Set = std::collections::HashSet<String>;
        let meet = |acc: &mut Option<Set>, s: &Set| match acc {
            Some(a) => a.retain(|c| s.contains(c)),
            None => *acc = Some(s.clone()),
        };
        let (mut target, mut old, mut new): (Option<Set>, Option<Set>, Option<Set>) =
            (None, None, None);
        let mut source: Option<std::collections::HashSet<(String, String)>> = None;
        let whens = self.whens.iter().filter_map(|n| match n.as_ref() {
            Some(ast::Node::MergeWhenClause(w)) => Some(w.as_ref()),
            _ => None,
        });
        for (when, when_facts) in whens.zip(self.when_facts) {
            let cmd = when.command_type;
            if !matches!(
                cmd,
                CmdType::CmdInsert | CmdType::CmdUpdate | CmdType::CmdDelete
            ) {
                continue;
            }
            let kind = when.match_kind;
            let facts = match kind {
                ast::MergeMatchKind::MergeWhenMatched => {
                    self.on_facts.clone().union(when_facts.clone())
                }
                _ => when_facts.clone(),
            };
            let source_cols: std::collections::HashSet<(String, String)> = match kind {
                ast::MergeMatchKind::MergeWhenNotMatchedBySource => Default::default(),
                _ => facts
                    .columns
                    .iter()
                    .filter(|(a, _)| a != self.target_alias)
                    .cloned()
                    .collect(),
            };
            match &mut source {
                Some(s) => s.retain(|c| source_cols.contains(c)),
                None => source = Some(source_cols),
            }
            if cmd == CmdType::CmdInsert {
                let k = if self.wt.insert_keeps(self.snapshot) {
                    self.inserted(when, &facts, params)
                } else {
                    RowKnowledge::default()
                };
                let nn = self.wt.row_not_null(self.snapshot, &k);
                meet(&mut target, &nn);
                meet(&mut new, &nn);
                continue;
            }
            let old_k = old_row_knowledge(self.wt, Some(&facts), self.target_alias);
            let old_nn = self.wt.row_not_null(self.snapshot, &old_k);
            meet(&mut old, &old_nn);
            if cmd == CmdType::CmdDelete {
                meet(&mut target, &old_nn);
                continue;
            }
            let new_k = if self.wt.update_keeps(self.snapshot) {
                let mut ctx = self.null_ctx.clone();
                ctx.add_where_facts(facts.clone());
                let set = set_values(
                    &when.target_list,
                    self.wt,
                    self.table_attrs,
                    expr::Ctx::new(self.both, &ctx, self.snapshot),
                    params,
                );
                let mut k = old_k;
                for a in self.snapshot.attributes_of(self.wt.base) {
                    if a.attgenerated.is_some() {
                        k.write(&a.attname, &ValueInfo::default());
                    }
                }
                for a in set_list_assigns(&when.target_list) {
                    if let Some(b) = self.wt.to_base.get(&a.column) {
                        k.write(b, &set.get(&a.column).cloned().unwrap_or_default());
                    }
                }
                k
            } else {
                RowKnowledge::default()
            };
            let new_nn = self.wt.row_not_null(self.snapshot, &new_k);
            meet(&mut target, &new_nn);
            meet(&mut new, &new_nn);
        }
        MergeKnown {
            target: target.unwrap_or_default(),
            old: old.unwrap_or_default(),
            new: new.unwrap_or_default(),
            source: source.unwrap_or_default(),
        }
    }

    /// What an INSERT action stores: its values, evaluated over the source
    /// row where `facts` hold, and the defaults.
    fn inserted(
        &self,
        when: &ast::MergeWhenClause,
        facts: &crate::nonnull::Facts,
        params: &mut ParamCollector,
    ) -> RowKnowledge {
        let names: Vec<(String, bool)> = if when.target_list.is_empty() {
            self.table_attrs
                .iter()
                .map(|a| (a.attname.clone(), false))
                .collect()
        } else {
            when.target_list
                .iter()
                .filter_map(|t| match t.as_ref() {
                    Some(ast::Node::ResTarget(rt)) => {
                        Some((rt.name.clone(), !rt.indirection.is_empty()))
                    }
                    _ => None,
                })
                .collect()
        };
        let mut ctx = self.null_ctx.clone();
        ctx.add_where_facts(facts.clone());
        let mut scratch = params.clone();
        let mut row = Vec::new();
        for ((name, indirected), val) in names.iter().zip(&when.values) {
            let Some(attr) = self.table_attrs.iter().find(|a| &a.attname == name) else {
                continue;
            };
            let info = if is_set_to_default(val.as_ref()) {
                None
            } else if *indirected {
                Some(ValueInfo::default())
            } else {
                let goal = TypeGoal::assignment(attr.atttypid).with_typmod(
                    self.snapshot
                        .effective_typmod(attr.atttypid, attr.atttypmod),
                );
                match expr::infer_expr(
                    val.as_ref(),
                    expr::Ctx::new(self.source_only, &ctx, self.snapshot),
                    &mut scratch,
                    goal,
                ) {
                    Ok(t) => Some(ValueInfo::assigned(val.as_ref(), &t, attr, self.snapshot)),
                    Err(_) => Some(ValueInfo::default()),
                }
            };
            row.push((name.clone(), info));
        }
        params.absorb_non_null_reads(&scratch);
        inserted_rows_knowledge(
            self.snapshot,
            self.wt,
            &[row],
            Overriding::from_kind(when.r#override),
        )
    }
}

/// What a MERGE requires of its target (transformMergeStmt's
/// `targetPerms`): the privilege of each action's command, INSERT on the
/// columns an INSERT action lists (or the leading ones its VALUES fill),
/// UPDATE on those an UPDATE action sets, and the defaults the INSERT
/// actions leave columns to.
fn note_merge_privileges(
    merge: &ast::MergeStmt,
    table_oid: crate::oid::PgClassOid,
    table_attrs: &[crate::pg_catalog::PgAttribute],
) {
    use crate::ddl::acl::bits;
    use crate::privileges::{ColumnAccess, note_column, note_default, note_relation};
    crate::privileges::note_merge_target(table_oid);
    for when_node in &merge.merge_when_clauses {
        let Some(ast::Node::MergeWhenClause(when)) = when_node.as_ref() else {
            continue;
        };
        match when.command_type {
            CmdType::CmdInsert => {
                crate::pg_catalog::note_relation_use(table_oid, 'a');
                note_relation(table_oid, bits::INSERT);
                crate::privileges::note_write(
                    table_oid,
                    crate::ddl::triggers::TRIGGER_TYPE_INSERT,
                    false,
                );
                let names: Vec<String> = if when.target_list.is_empty() {
                    table_attrs
                        .iter()
                        .filter(|a| a.attnum > 0)
                        .take(when.values.len())
                        .map(|a| a.attname.clone())
                        .collect()
                } else {
                    when.target_list
                        .iter()
                        .filter_map(|t| match t.as_ref() {
                            Some(ast::Node::ResTarget(rt)) => Some(rt.name.clone()),
                            _ => None,
                        })
                        .collect()
                };
                for name in &names {
                    note_column(table_oid, name, ColumnAccess::Insert);
                }
                for a in table_attrs.iter().filter(|a| a.attnum > 0) {
                    let defaulted = match names.iter().position(|n| *n == a.attname) {
                        None => true,
                        Some(i) => when
                            .values
                            .get(i)
                            .is_some_and(|n| is_set_to_default(n.as_ref())),
                    };
                    if defaulted {
                        note_default(table_oid, a.attnum);
                    }
                }
            }
            CmdType::CmdUpdate => {
                crate::pg_catalog::note_relation_use(table_oid, 'w');
                note_relation(table_oid, bits::UPDATE);
                crate::privileges::note_write(
                    table_oid,
                    crate::ddl::triggers::TRIGGER_TYPE_UPDATE,
                    !merge.relation.as_ref().is_some_and(|r| r.inh),
                );
                for t in &when.target_list {
                    if let Some(ast::Node::ResTarget(rt)) = t.as_ref() {
                        note_column(table_oid, &rt.name, ColumnAccess::Update);
                        // `SET c = DEFAULT` runs the column's default
                        // (rewriteTargetListIU over the MERGE action).
                        if is_set_to_default(rt.val.as_ref())
                            && let Some(a) = table_attrs.iter().find(|a| a.attname == rt.name)
                        {
                            note_default(table_oid, a.attnum);
                        }
                    }
                }
            }
            CmdType::CmdDelete => {
                crate::pg_catalog::note_relation_use(table_oid, 'd');
                note_relation(table_oid, bits::DELETE);
                crate::privileges::note_write(
                    table_oid,
                    crate::ddl::triggers::TRIGGER_TYPE_DELETE,
                    !merge.relation.as_ref().is_some_and(|r| r.inh),
                );
            }
            // DO NOTHING requires SELECT, so that the target relation is
            // never one with no privileges to check at all.
            CmdType::CmdNothing => note_relation(table_oid, bits::SELECT),
            _ => {}
        }
    }
}
