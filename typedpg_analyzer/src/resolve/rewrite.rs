//! The rewriter's checks on a data-modifying statement's result relation
//! (PG's `RewriteQuery`, rewriteHandler.c): rules firing on it, and — for a
//! view — automatic update through its base relation (`rewriteTargetView`),
//! recursing down nested views. Parse analysis has finished by then, so
//! these errors come after every analysis error of the statement.
//!
//! Each level runs `rewriteTargetListIU` over the target lists first (a
//! generated or `GENERATED ALWAYS` identity column of a base relation
//! reached through a view only accepts DEFAULT; a view's own column
//! defaults replace DEFAULT / omitted values), then `matchLocks` /
//! `fireRules`, then the view's auto-update.

use super::*;
use crate::ddl::triggers::{TRIGGER_TYPE_DELETE, TRIGGER_TYPE_INSERT, TRIGGER_TYPE_UPDATE};
use crate::pg_catalog::RelKind;

use typedpg_pg_query::ast::{self, CmdType};

/// A data-modifying event (`CMD_INSERT` / `CMD_UPDATE` / `CMD_DELETE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DmlEvent {
    Insert,
    Update,
    Delete,
}

impl DmlEvent {
    pub(crate) fn cmd_type(self) -> CmdType {
        match self {
            DmlEvent::Insert => CmdType::CmdInsert,
            DmlEvent::Update => CmdType::CmdUpdate,
            DmlEvent::Delete => CmdType::CmdDelete,
        }
    }

    pub(crate) fn trigger_bit(self) -> i32 {
        match self {
            DmlEvent::Insert => TRIGGER_TYPE_INSERT,
            DmlEvent::Update => TRIGGER_TYPE_UPDATE,
            DmlEvent::Delete => TRIGGER_TYPE_DELETE,
        }
    }
}

/// An INSERT's `OVERRIDING` clause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Overriding {
    #[default]
    NotSet,
    /// `OVERRIDING USER VALUE`: the values given for identity columns are
    /// discarded in favour of the sequence (rewriteTargetListIU).
    UserValue,
    /// `OVERRIDING SYSTEM VALUE`: a GENERATED ALWAYS identity column takes
    /// the value given.
    SystemValue,
}

impl Overriding {
    /// The parse tree's `OverridingKind`.
    pub(crate) fn from_kind(kind: ast::OverridingKind) -> Self {
        match kind {
            ast::OverridingKind::OverridingUserValue => Overriding::UserValue,
            ast::OverridingKind::OverridingSystemValue => Overriding::SystemValue,
            ast::OverridingKind::OverridingNotSet => Overriding::NotSet,
        }
    }
}

/// One assignment of a target list: the column (by name, at the current
/// relation) and whether every value it gets is a `DEFAULT` marker.
#[derive(Clone, Debug)]
pub(crate) struct Assign {
    pub(crate) column: String,
    pub(crate) default: bool,
    /// Some value is a bare `NULL` written to the whole column.
    pub(crate) null: bool,
    /// The value is assigned into the column (`col[i]`, `col.f`):
    /// process_matched_tle merges several such assignments to one column.
    pub(crate) indirected: bool,
}

/// An INSERT / UPDATE / DELETE, or one MERGE action (`None` = DO NOTHING).
#[derive(Clone, Debug)]
pub(crate) struct Action {
    pub(crate) event: Option<DmlEvent>,
    /// The target list (INSERT / UPDATE).
    pub(crate) assigns: Vec<Assign>,
    /// The INSERT's `OVERRIDING` clause.
    pub(crate) overriding: Overriding,
}

/// What the rewriter sees of a data-modifying statement.
#[derive(Clone, Debug)]
pub(crate) struct Rewrite {
    /// `true` for MERGE (its `actions` are the WHEN clauses), else the
    /// statement is its single action.
    pub(crate) merge: bool,
    pub(crate) actions: Vec<Action>,
    /// `INSERT … ON CONFLICT`: `Some(None)` for DO NOTHING,
    /// `Some(Some(set))` for DO UPDATE SET.
    pub(crate) on_conflict: Option<Option<Vec<Assign>>>,
    pub(crate) returning: bool,
    /// Every column the statement names as a target (the result RTE's
    /// `insertedCols` / `updatedCols`), DEFAULT ones included.
    pub(crate) listed: Vec<String>,
    /// The error building the statement's rows raises whenever it runs
    /// (an INSERT VALUES's `NULL::d`, for a domain `d` rejecting NULL):
    /// reported when a rule action carrying it always runs.
    pub(crate) row_error: Option<String>,
}

impl Rewrite {
    /// A plain INSERT / UPDATE / DELETE.
    pub(crate) fn single(event: DmlEvent, assigns: Vec<Assign>, overriding: Overriding) -> Self {
        Rewrite {
            listed: assigns.iter().map(|a| a.column.clone()).collect(),
            merge: false,
            actions: vec![Action {
                event: Some(event),
                assigns,
                overriding,
            }],
            on_conflict: None,
            returning: false,
            row_error: None,
        }
    }
}

/// Whether a RETURNING clause returns anything.
pub(crate) fn has_returning(clause: Option<&ast::ReturningClause>) -> bool {
    clause.is_some_and(|c| !c.exprs.is_empty())
}

/// The assignments of an UPDATE-style SET list (`col = v`, `col[i] = v`,
/// `(a, b) = (v, w)`): a whole-column `DEFAULT` keeps the column's default.
pub(crate) fn set_list_assigns(target_list: &[Option<ast::Node>]) -> Vec<Assign> {
    target_list
        .iter()
        .filter_map(|t| match t.as_ref() {
            Some(ast::Node::ResTarget(rt)) => Some(rt),
            _ => None,
        })
        .map(|rt| {
            let default = rt.indirection.is_empty()
                && match rt.val.as_ref() {
                    Some(ast::Node::SetToDefault(_)) => true,
                    // `(a, b) = (DEFAULT, …)`: the row's element.
                    Some(ast::Node::MultiAssignRef(m)) => match m.source.as_ref() {
                        Some(ast::Node::RowExpr(row)) => row
                            .args
                            .get((m.colno as usize).wrapping_sub(1))
                            .is_some_and(|n| is_set_to_default(n.as_ref())),
                        _ => false,
                    },
                    _ => false,
                };
            Assign {
                column: rt.name.clone(),
                default,
                null: rt.indirection.is_empty() && is_sql_null_literal(rt.val.as_ref()),
                indirected: !rt.indirection.is_empty(),
            }
        })
        .collect()
}

/// Run the rewriter's checks for `rw` against result relation `relid`.
pub(crate) fn check_rewrite(
    snapshot: &PgCatalog,
    relid: crate::oid::PgClassOid,
    rw: &Rewrite,
) -> Result<(), AnalyzeError> {
    let collected = RULE_ACTIONS.with(|c| match c.borrow_mut().as_mut() {
        Some(actions) => {
            actions.push((relid, rw.clone()));
            true
        }
        None => false,
    });
    if collected {
        return Ok(());
    }
    let mut errors = DeferredErrors::default();
    let mut rule_reads = Vec::new();
    crate::expr::plan_time_checks_set(crate::expr::rule_products_planned(), || {
        rewrite_level(
            snapshot,
            relid,
            rw,
            Reach::Statement,
            &mut errors,
            &mut Vec::new(),
            &mut rule_reads,
        )
    })?;
    // QueryRewrite then runs fireRIRrules over every product query: the
    // views a fired rule's condition and actions read are expanded too.
    if crate::expr::rewritten()
        && let Some(relname) = crate::ddl::views::relations_rule_recursion(snapshot, rule_reads)
    {
        return Err(crate::pgmsg::infinite_rule_recursion(&relname).finalize_implicit());
    }
    errors.planning.or(errors.execution).map_or(Ok(()), Err)
}

/// The errors the statement raises after the rewriter's: planning a
/// product query (a rule action's constant out of range), then executing
/// one (the NOT NULL violation a bare `NULL` written through a view or an
/// unconditional rule raises).
#[derive(Default)]
struct DeferredErrors {
    planning: Option<AnalyzeError>,
    execution: Option<AnalyzeError>,
}

/// The relations rule `rule` (on `relid`) reads in its condition and
/// actions, as it bound them when it was created (its `pg_depend` rows).
fn rule_relations(
    snapshot: &PgCatalog,
    rule: &crate::ddl::rules::Rule,
) -> Vec<crate::oid::PgClassOid> {
    use crate::ddl::depend::PG_REWRITE_RELID;
    use crate::pg_catalog::PG_CLASS_RELID;
    let mut out = Vec::new();
    for d in snapshot.iter_pg_depend() {
        if d.classid == PG_REWRITE_RELID && d.objid == rule.oid && d.refclassid == PG_CLASS_RELID {
            let rel = crate::oid::PgClassOid::from_nonzero(d.refobjid.into_nonzero());
            if !out.contains(&rel) {
                out.push(rel);
            }
        }
    }
    out
}

/// A rule action's result relation and what the rewriter sees of it.
pub(crate) type RuleAction = (crate::oid::PgClassOid, Rewrite);

thread_local! {
    /// Set while a rule's actions are analyzed ([`collect_rule_actions`]).
    static RULE_ACTIONS: std::cell::RefCell<Option<Vec<RuleAction>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` (transformRuleStmt's analysis of a rule's actions) without the
/// rewriter: PG rewrites an action only when a statement fires the rule.
/// What the rewriter would have been handed is returned alongside.
pub(crate) fn collect_rule_actions<R>(f: impl FnOnce() -> R) -> (R, Vec<RuleAction>) {
    let prev = RULE_ACTIONS.with(|c| c.replace(Some(Vec::new())));
    let out = f();
    let actions = RULE_ACTIONS.with(|c| c.replace(prev)).unwrap_or_default();
    (out, actions)
}

/// Whether a rule's actions are being analyzed ([`collect_rule_actions`]).
pub(crate) fn collecting_rule_actions() -> bool {
    RULE_ACTIONS.with(|c| c.borrow().is_some())
}

/// Where a query `RewriteQuery` rewrites comes from, for the NOT NULL
/// violation a bare `NULL` it writes raises at execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    /// The statement itself, whose analysis reported it.
    Statement,
    /// A product query run whenever the statement is: an unconditional
    /// rule's action (whose analysis at CREATE RULE didn't report it), the
    /// statement rewritten through a view to its base relation — reached
    /// through those only.
    Always,
    /// A product query run only for the rows a rule's qualification
    /// accepts: a conditional rule's action, and every product query
    /// derived from it (rewriteRuleAction ANDs the query's qualification
    /// into the actions of the rules it fires, and the view's rewrite keeps
    /// it).
    Conditional,
}

impl Reach {
    /// The reach of a product query of this one: a rule's action
    /// (`conditional` for a rule with a WHERE) or the view's rewrite.
    fn product(self, conditional: bool) -> Reach {
        if conditional || self == Reach::Conditional {
            Reach::Conditional
        } else {
            Reach::Always
        }
    }
}

/// One `RewriteQuery` level. `errors` collects what the product queries
/// raise once planned, and the NOT NULL violation a bare `NULL` written by
/// a product query that always runs (see [`Reach`]) raises at execution —
/// after every rewriter error;
/// `rewrite_events` holds the (relation, event) pairs whose product
/// queries are being rewritten.
fn rewrite_level(
    snapshot: &PgCatalog,
    relid: crate::oid::PgClassOid,
    rw: &Rewrite,
    reach: Reach,
    errors: &mut DeferredErrors,
    rewrite_events: &mut Vec<(crate::oid::PgClassOid, Option<DmlEvent>)>,
    rule_reads: &mut Vec<crate::oid::PgClassOid>,
) -> Result<(), AnalyzeError> {
    let Some(class) = snapshot.pg_class.get(&relid) else {
        return Ok(());
    };
    let relname = class.relname.as_str();
    let is_view = class.relkind == RelKind::View;

    // CheckValidResultRel (ExecInitModifyTable): the executor never
    // changes a materialized view or a sequence — every execution fails,
    // whatever the rows.
    let unchangeable = match class.relkind {
        RelKind::MaterializedView => Some("materialized view"),
        RelKind::Sequence => Some("sequence"),
        _ => None,
    };
    if let Some(kind) = unchangeable
        && !rw.merge
        && super::executor_starts()
        && errors.execution.is_none()
    {
        errors.execution =
            Some(crate::pgmsg::cannot_change_relation(kind, relname).finalize_implicit());
    }
    // A foreign result relation: the planner opens its wrapper's routine
    // (make_modifytable's GetFdwRoutineByRelId), which fails when the
    // wrapper has no handler; CheckValidResultRel (ExecInitModifyTable)
    // then needs the routine's callback for the command. Either fails
    // every execution, whatever the rows. (MERGE never takes a foreign
    // table: parse analysis refuses it.)
    if !rw.merge
        && let Some((wrapper, routine)) = crate::ddl::fdw::table_routine(snapshot, relid)
    {
        use crate::ddl::fdw::FdwRoutine;
        match routine {
            FdwRoutine::NoHandler
                if crate::expr::plan_time_checks() && errors.planning.is_none() =>
            {
                errors.planning = Some(
                    crate::error::RawError::new(
                        AnalyzeError::ObjectNotInPrerequisiteState(
                            crate::ddl::fdw::no_handler_message(&wrapper),
                        ),
                        None,
                        None,
                    )
                    .finalize_implicit(),
                );
            }
            FdwRoutine::Known(r) if super::executor_starts() && errors.execution.is_none() => {
                let refused = match rw.actions.first().and_then(|a| a.event) {
                    Some(DmlEvent::Insert) if !r.insert => Some("insert into"),
                    Some(DmlEvent::Update) if !r.update => Some("update"),
                    Some(DmlEvent::Delete) if !r.delete => Some("delete from"),
                    _ => None,
                };
                if let Some(verb) = refused {
                    errors.execution = Some(
                        crate::error::RawError::new(
                            AnalyzeError::FeatureNotSupported(format!(
                                "cannot {verb} foreign table \"{relname}\""
                            )),
                            None,
                            None,
                        )
                        .finalize_implicit(),
                    );
                }
            }
            _ => {}
        }
    }
    let attrs = snapshot.attributes_of(relid);

    // rewriteTargetListIU.
    let mut actions = Vec::with_capacity(rw.actions.len());
    for action in &rw.actions {
        let assigns = match action.event {
            Some(event @ (DmlEvent::Insert | DmlEvent::Update)) => {
                target_list_iu(attrs, event, &action.assigns, action.overriding, is_view)?
            }
            _ => Vec::new(),
        };
        actions.push(Action {
            assigns,
            ..action.clone()
        });
    }
    let on_conflict = match &rw.on_conflict {
        Some(Some(set)) => Some(Some(target_list_iu(
            attrs,
            DmlEvent::Update,
            set,
            Overriding::NotSet,
            is_view,
        )?)),
        other => other.clone(),
    };

    // matchLocks: enabled non-SELECT rules; MERGE supports none. hasUpdate
    // counts every UPDATE rule, enabled or not.
    let rules: Vec<&crate::ddl::rules::Rule> = snapshot
        .rules
        .get(&relid)
        .map(|rs| rs.iter().collect())
        .unwrap_or_default();
    let has_update_rule = rules.iter().any(|r| r.event == CmdType::CmdUpdate);
    let active = |r: &&&crate::ddl::rules::Rule| r.enabled && r.event != CmdType::CmdSelect;
    if rw.merge && rules.iter().any(|r| active(&r)) {
        return Err(crate::pgmsg::merge_on_relation_with_rules(relname).finalize_implicit());
    }

    // fireRules for the statement's event.
    let event = if rw.merge {
        None
    } else {
        rw.actions.first().and_then(|a| a.event)
    };
    let matching: Vec<&&crate::ddl::rules::Rule> = rules
        .iter()
        .filter(|r| active(r) && Some(r.event) == event.map(DmlEvent::cmd_type))
        .collect();
    let instead = matching.iter().any(|r| r.instead && !r.conditional);
    let qual_product = matching.iter().any(|r| r.instead && r.conditional);
    let rule_returning = matching
        .iter()
        .any(|r| r.instead && !r.conditional && r.returning);
    let product_queries = matching.iter().any(|r| r.has_actions);
    for rule in matching.iter().filter(|r| r.has_actions) {
        rule_reads.extend(rule_relations(snapshot, rule));
    }

    // A product query that always runs builds its rows: a NULL cast to a
    // domain rejecting NULL fails there, before any NOT NULL column
    // (ExecConstraints) — unless a DO INSTEAD rule replaces it.
    if reach == Reach::Always
        && errors.execution.is_none()
        && let Some(msg) = &rw.row_error
        && !super::dml::returning_rewritten(snapshot, relid, &[DmlEvent::Insert])
    {
        errors.execution = Some(AnalyzeError::Invalid(msg.clone()));
    }
    // The fired rules' actions are planned whenever the statement is,
    // their condition whatever it is — but one an unconditional INSTEAD
    // rule replaces in turn isn't.
    if crate::expr::plan_time_checks() && errors.planning.is_none() {
        let replaced = |target: Option<(crate::oid::PgClassOid, CmdType)>| {
            target.is_some_and(|(rel, cmd)| {
                snapshot.rules.get(&rel).is_some_and(|rs| {
                    rs.iter()
                        .any(|r| r.enabled && r.instead && !r.conditional && r.event == cmd)
                })
            })
        };
        errors.planning = matching
            .iter()
            .flat_map(|r| &r.plan_errors)
            .find(|p| !replaced(p.target))
            .map(|p| p.error.clone());
    }

    if reach == Reach::Always && !is_view && errors.execution.is_none() {
        let written = actions
            .iter()
            .filter_map(|a| Some((a.event?, &a.assigns)))
            .chain(
                on_conflict
                    .iter()
                    .flatten()
                    .map(|set| (DmlEvent::Update, set)),
            );
        'outer: for (event, assigns) in written {
            for a in assigns.iter().filter(|a| a.null) {
                if let Some(att) = attrs.iter().find(|att| att.attname == a.column)
                    && let Some(err) = null_assignment_error(
                        att,
                        snapshot,
                        relname,
                        if event == DmlEvent::Insert {
                            "insert"
                        } else {
                            "assign"
                        },
                        super::written_row::Firing::default(),
                    )
                {
                    errors.execution = Some(err);
                    break 'outer;
                }
            }
        }
    }

    let mut updatable_view = false;
    let mut view_product = None;
    if !instead && is_view && !view_has_instead_trigger(snapshot, relid, event, &actions) {
        if qual_product && let Some(event) = event {
            return Err(crate::pgmsg::view_not_updatable(
                event,
                relname,
                "Views with conditional DO INSTEAD rules are not automatically updatable.",
                false,
            )
            .finalize_implicit());
        }
        let rewritten = Rewrite {
            actions,
            on_conflict,
            ..rw.clone()
        };
        view_product = rewrite_target_view(snapshot, relid, relname, rw, &rewritten)?;
        updatable_view = true;
    }

    // The product queries — the fired rules' actions and the statement
    // rewritten against a view's base relation (after the actions for
    // INSERT, before them otherwise) — are rewritten in turn; a relation
    // and event already being rewritten means the rules recurse.
    let mut products: Vec<(&RuleAction, Reach)> = matching
        .iter()
        .flat_map(|r| {
            let reach = reach.product(r.conditional);
            r.actions.iter().map(move |p| (p, reach))
        })
        .collect();
    if let Some(view) = &view_product {
        let at = if event == Some(DmlEvent::Insert) {
            products.len()
        } else {
            0
        };
        products.insert(at, (view, reach.product(false)));
    }
    if product_queries || view_product.is_some() {
        if rewrite_events.contains(&(relid, event)) {
            return Err(crate::pgmsg::infinite_rule_recursion(relname).finalize_implicit());
        }
        rewrite_events.push((relid, event));
        for ((target, product), reach) in products {
            rewrite_level(
                snapshot,
                *target,
                product,
                reach,
                errors,
                rewrite_events,
                rule_reads,
            )?;
        }
        rewrite_events.pop();
    }

    if let Some(event) = event
        && (instead || qual_product)
        && rw.returning
        && !rule_returning
        && !updatable_view
    {
        return Err(
            crate::pgmsg::returning_without_instead_rule_returning(event, relname)
                .finalize_implicit(),
        );
    }
    if rw.on_conflict.is_some() && (product_queries || has_update_rule) && !updatable_view {
        return Err(crate::pgmsg::on_conflict_with_rules().finalize_implicit());
    }
    Ok(())
}

/// rewriteTargetListIU over one target list of relation `attrs`: the
/// GENERATED ALWAYS / generated-column checks, and the
/// resulting target list — a view column's default replaces a DEFAULT (or,
/// for INSERT, a missing value); without one, INSERT drops the DEFAULT and
/// UPDATE sets NULL; generated columns never stay in it.
fn target_list_iu(
    attrs: &[crate::pg_catalog::PgAttribute],
    event: DmlEvent,
    assigns: &[Assign],
    overriding: Overriding,
    is_view: bool,
) -> Result<Vec<Assign>, AnalyzeError> {
    // process_matched_tle, over the target list in order: several
    // assignments to one column merge only when each assigns into it. Two
    // columns of a view mapped onto one base column meet here, one level
    // below the view (the parser rejects a column named twice).
    for (i, a) in assigns.iter().enumerate() {
        if assigns[..i]
            .iter()
            .any(|prev| prev.column == a.column && !(prev.indirected && a.indirected))
        {
            return Err(crate::error::RawError::new(
                AnalyzeError::SyntaxError(format!(
                    "multiple assignments to same column \"{}\"",
                    a.column
                )),
                None,
                None,
            )
            .finalize_implicit());
        }
    }
    let mut out = Vec::new();
    for att in attrs {
        let Some(assigned) = assigns.iter().find(|a| a.column == att.attname) else {
            // INSERT fills a missing column with its default; only a view's
            // own default is a value for the relation below it.
            if event == DmlEvent::Insert && is_view && att.atthasdef {
                out.push(Assign {
                    column: att.attname.clone(),
                    default: false,
                    null: false,
                    indirected: false,
                });
            }
            continue;
        };
        // OVERRIDING USER VALUE: an identity column takes its sequence's
        // next value, whatever was given.
        if event == DmlEvent::Insert
            && overriding == Overriding::UserValue
            && att.attidentity.is_some()
        {
            out.push(Assign {
                column: att.attname.clone(),
                default: false,
                null: false,
                indirected: false,
            });
            continue;
        }
        if !assigned.default {
            let identity_always = att.attidentity == Some(AttIdentity::Always);
            match event {
                DmlEvent::Insert if identity_always && overriding == Overriding::NotSet => {
                    return Err(crate::pgmsg::insert_non_default_into_generated(
                        &att.attname,
                        true,
                    )
                    .finalize_implicit());
                }
                DmlEvent::Update if identity_always => {
                    return Err(
                        crate::pgmsg::update_generated_to_non_default(&att.attname, true)
                            .finalize_implicit(),
                    );
                }
                _ => {}
            }
            if att.attgenerated.is_some() {
                return Err(match event {
                    DmlEvent::Insert => {
                        crate::pgmsg::insert_non_default_into_generated(&att.attname, false)
                    }
                    _ => crate::pgmsg::update_generated_to_non_default(&att.attname, false),
                }
                .finalize_implicit());
            }
        }
        if att.attgenerated.is_some() {
            continue;
        }
        if !assigned.default {
            out.push(assigned.clone());
        } else if (is_view && att.atthasdef) || event == DmlEvent::Update {
            // build_column_default: the view's default, or (UPDATE) NULL.
            out.push(Assign {
                column: att.attname.clone(),
                default: false,
                null: !(is_view && att.atthasdef),
                indirected: false,
            });
        }
    }
    Ok(out)
}

/// view_has_instead_trigger: an INSTEAD OF row trigger for the event — for
/// MERGE, for every action that isn't DO NOTHING.
fn view_has_instead_trigger(
    snapshot: &PgCatalog,
    relid: crate::oid::PgClassOid,
    event: Option<DmlEvent>,
    actions: &[Action],
) -> bool {
    let triggers = snapshot.triggers.get(&relid);
    let has = |e: DmlEvent| {
        triggers.is_some_and(|ts| ts.iter().any(|t| t.is_instead_row_for(e.trigger_bit())))
    };
    match event {
        Some(e) => has(e),
        None => actions.iter().filter_map(|a| a.event).all(has),
    }
}

/// rewriteTargetView: the view must be automatically updatable and every
/// column the statement modifies must be one of its base relation's; the
/// statement continues against the base relation, which is returned.
fn rewrite_target_view(
    snapshot: &PgCatalog,
    relid: crate::oid::PgClassOid,
    relname: &str,
    rw: &Rewrite,
    rewritten: &Rewrite,
) -> Result<Option<(crate::oid::PgClassOid, Rewrite)>, AnalyzeError> {
    let (actions, on_conflict) = (&rewritten.actions, &rewritten.on_conflict);
    // Views not defined through DDL here (seeded system views) carry no
    // stored query analysis; leave them alone.
    let Some(upd) = snapshot.view_updatability.get(&relid) else {
        return Ok(None);
    };
    let insert_or_update = rw
        .actions
        .iter()
        .any(|a| matches!(a.event, Some(DmlEvent::Insert | DmlEvent::Update)));
    if let Some(reason) = upd.reason(insert_or_update) {
        // error_view_not_updatable: for MERGE, the first action without
        // an INSTEAD OF trigger names the event.
        let event = rw.actions.iter().filter_map(|a| a.event).find(|&e| {
            !rw.merge
                || !snapshot
                    .triggers
                    .get(&relid)
                    .is_some_and(|ts| ts.iter().any(|t| t.is_instead_row_for(e.trigger_bit())))
        });
        return match event {
            Some(event) => Err(
                crate::pgmsg::view_not_updatable(event, relname, reason, rw.merge)
                    .finalize_implicit(),
            ),
            None => Ok(None),
        };
    }
    let view_attrs = snapshot.attributes_of(relid);
    if insert_or_update {
        // The modified columns: those the statement names (insertedCols /
        // updatedCols) plus the rewritten target lists (view defaults).
        let modified = |name: &str| {
            rw.listed.iter().any(|x| x == name)
                || actions
                    .iter()
                    .any(|a| a.assigns.iter().any(|x| x.column == name))
                || matches!(on_conflict, Some(Some(set)) if set.iter().any(|x| x.column == name))
        };
        for (att, col) in view_attrs.iter().zip(&upd.columns) {
            if let Err(reason) = col
                && modified(&att.attname)
            {
                let verb = if rw.merge {
                    "merge into"
                } else if rw.actions.first().and_then(|a| a.event) == Some(DmlEvent::Update) {
                    "update"
                } else {
                    "insert into"
                };
                return Err(crate::pgmsg::view_column_not_updatable(
                    verb,
                    &att.attname,
                    relname,
                    reason,
                )
                .finalize_implicit());
            }
        }
    }
    if rw.merge
        && rw
            .actions
            .iter()
            .filter_map(|a| a.event)
            .any(|e| view_has_instead_trigger(snapshot, relid, Some(e), &[]))
    {
        return Err(crate::pgmsg::merge_view_partial_instead_triggers(relname).finalize_implicit());
    }

    // Continue against the base relation, with the view's columns renamed
    // to the base columns they are.
    let Some(base) = upd.base else {
        return Ok(None);
    };
    let base_attrs = snapshot.attributes_of(base);
    let base_name = |column: &str| -> Option<String> {
        let pos = view_attrs.iter().position(|v| v.attname == column)?;
        let attnum = *upd.columns.get(pos)?.as_ref().ok()?;
        let base_att = base_attrs.iter().find(|b| b.attnum == attnum)?;
        Some(base_att.attname.clone())
    };
    let to_base = |assigns: &[Assign]| -> Vec<Assign> {
        assigns
            .iter()
            .filter_map(|a| {
                Some(Assign {
                    column: base_name(&a.column)?,
                    ..a.clone()
                })
            })
            .collect()
    };
    let base_rw = Rewrite {
        merge: rw.merge,
        actions: actions
            .iter()
            .map(|a| Action {
                assigns: to_base(&a.assigns),
                ..a.clone()
            })
            .collect(),
        on_conflict: on_conflict
            .as_ref()
            .map(|oc| oc.as_ref().map(|set| to_base(set))),
        returning: rw.returning,
        listed: rw.listed.iter().filter_map(|c| base_name(c)).collect(),
        row_error: rw.row_error.clone(),
    };
    Ok(Some((base, base_rw)))
}

/// A product query's `querySource`, as `fireRules` stamps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuerySource {
    Original,
    InsteadRule,
    QualInsteadRule,
    NonInsteadRule,
}

/// What `RewriteQuery` turns a statement of `event` on `relid` into: its
/// queries' commands and sources — the fired rules' actions (each
/// rewritten in turn), the statement rewritten onto an automatically
/// updatable view's base relation, and the statement itself unless an
/// unconditional INSTEAD rule replaced it (first for INSERT, last
/// otherwise).
fn rewritten_queries(
    snapshot: &PgCatalog,
    relid: crate::oid::PgClassOid,
    cmd: CmdType,
    source: QuerySource,
    events: &mut Vec<(crate::oid::PgClassOid, CmdType)>,
) -> Vec<(CmdType, QuerySource)> {
    let event = match cmd {
        CmdType::CmdInsert => Some(DmlEvent::Insert),
        CmdType::CmdUpdate => Some(DmlEvent::Update),
        CmdType::CmdDelete => Some(DmlEvent::Delete),
        _ => None,
    };
    let Some(event) = event else {
        return vec![(cmd, source)];
    };
    // A recursion the real rewrite reports as an error of its own.
    if events.contains(&(relid, cmd)) {
        return vec![(cmd, source)];
    }
    events.push((relid, cmd));
    // matchLocks, in the relation's rule order (by name).
    let mut matching: Vec<&crate::ddl::rules::Rule> = snapshot
        .rules
        .get(&relid)
        .map(|rs| rs.iter().filter(|r| r.enabled && r.event == cmd).collect())
        .unwrap_or_default();
    matching.sort_by(|a, b| a.name.cmp(&b.name));
    let instead = matching.iter().any(|r| r.instead && !r.conditional);
    let qual_product = matching.iter().any(|r| r.instead && r.conditional);

    let mut out: Vec<(CmdType, QuerySource)> = Vec::new();
    for rule in &matching {
        let qsrc = match (rule.instead, rule.conditional) {
            (true, true) => QuerySource::QualInsteadRule,
            (true, false) => QuerySource::InsteadRule,
            (false, _) => QuerySource::NonInsteadRule,
        };
        let mut dml = rule.actions.iter();
        for &action_cmd in &rule.action_cmds {
            match action_cmd {
                CmdType::CmdInsert | CmdType::CmdUpdate | CmdType::CmdDelete => match dml.next() {
                    Some((target, _)) => out.extend(rewritten_queries(
                        snapshot, *target, action_cmd, qsrc, events,
                    )),
                    None => out.push((action_cmd, qsrc)),
                },
                other => out.push((other, qsrc)),
            }
        }
    }
    let mut replaced = instead;
    let is_view = snapshot
        .pg_class
        .get(&relid)
        .is_some_and(|c| c.relkind == RelKind::View);
    if !instead
        && !qual_product
        && is_view
        && !view_has_instead_trigger(snapshot, relid, Some(event), &[])
        && let Some(base) = snapshot.view_updatability.get(&relid).and_then(|u| u.base)
    {
        let base_queries = rewritten_queries(snapshot, base, cmd, source, events);
        if event == DmlEvent::Insert {
            out.extend(base_queries);
        } else {
            out.splice(0..0, base_queries);
        }
        replaced = true;
    }
    if !replaced {
        if event == DmlEvent::Insert {
            out.insert(0, (cmd, source));
        } else {
            out.push((cmd, source));
        }
    }
    events.pop();
    out
}

/// `RewriteQuery`'s treatment of a data-modifying WITH query: it must come
/// out of the rewriter as exactly one query, so only unconditional,
/// single-statement DO INSTEAD rules (or none) are supported on its target
/// (0A000 otherwise).
pub(crate) fn check_with_query_rules(
    snapshot: &PgCatalog,
    relid: crate::oid::PgClassOid,
    cmd: CmdType,
) -> Result<(), AnalyzeError> {
    let queries = rewritten_queries(snapshot, relid, cmd, QuerySource::Original, &mut Vec::new());
    let unsupported = |what: &str| {
        crate::error::RawError::new(
            AnalyzeError::FeatureNotSupported(format!(
                "{what} rules are not supported for data-modifying statements in WITH"
            )),
            None,
            None,
        )
        .finalize_implicit()
    };
    match queries.as_slice() {
        [
            (CmdType::CmdSelect | CmdType::CmdInsert | CmdType::CmdUpdate | CmdType::CmdDelete, _),
        ] => Ok(()),
        [_] => Err(unsupported("DO INSTEAD NOTIFY")),
        many => Err(unsupported(not_one_query(many))),
    }
}

/// Which rules made `RewriteQuery` return no query or several (`many`),
/// as the callers wanting exactly one name them: the first query a
/// conditional DO INSTEAD or a DO ALSO rule added, else several DO INSTEAD
/// actions.
fn not_one_query(many: &[(CmdType, QuerySource)]) -> &'static str {
    if many.is_empty() {
        return "DO INSTEAD NOTHING";
    }
    for (_, src) in many {
        match src {
            QuerySource::QualInsteadRule => return "conditional DO INSTEAD",
            QuerySource::NonInsteadRule => return "DO ALSO",
            _ => {}
        }
    }
    "multi-statement DO INSTEAD"
}

/// BeginCopyTo's check of what `pg_analyze_and_rewrite` made of a COPY
/// query, a statement of `cmd` on `relid`: exactly one query, whose
/// command is returned (the statement's own, a rule action's — a NOTIFY's
/// `CmdUtility` — or the statement's rewritten onto a view's base
/// relation); otherwise the error naming the rules (0A000).
pub(crate) fn copy_query_rewritten(
    snapshot: &PgCatalog,
    relid: crate::oid::PgClassOid,
    cmd: CmdType,
) -> Result<CmdType, String> {
    let queries = rewritten_queries(snapshot, relid, cmd, QuerySource::Original, &mut Vec::new());
    match queries.as_slice() {
        [(cmd, _)] => Ok(*cmd),
        many => Err(format!(
            "{} rules are not supported for COPY",
            not_one_query(many)
        )),
    }
}
