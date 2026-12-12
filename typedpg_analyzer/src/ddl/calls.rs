//! The user code a statement runs without the analyzer following it, and
//! what that code may change.
//!
//! A migration's statement may run routines the migrations created in ways
//! the analyzer doesn't follow statement by statement: a function called
//! once per row of a query (`SELECT grant_to(name) FROM machines`), in an
//! expression, from a `SECURITY DEFINER` body or one with `SET` clauses
//! (run as its owner, under its settings), an aggregate's support
//! functions, a column default, a constraint, an operator or a cast backed
//! by one, a view's or a policy's function, a rule's actions, a trigger a
//! write fires (the foreign keys' cascades and a view's base table's too),
//! an event trigger a DDL statement fires. None of those is run; what they
//! *may* change is recorded as uncertain instead ([`super::uncertain`]),
//! from their bodies' statements, as for a `DO` block whose effect depends
//! on table rows: every statement of the body may run, any number of
//! times, with any arguments.
//!
//! What a statement reaches is found two ways. Syntactically: the routines
//! it names (by name, in every schema — the search path the call runs
//! under may differ), the triggers and rules of the relations it writes
//! (for the events it writes them with, enabled or not), the event
//! triggers of a DDL statement. And, for a query the analyzer analyzes,
//! through the privilege checker's walk of what it runs
//! ([`crate::privileges::routines_reached`]): defaults, constraints,
//! operators, casts, views and policies, recursively.
//!
//! A body in a language the analyzer doesn't read may change anything, but
//! for C and internal functions (extensions' and built-ins'), taken to
//! change no catalog — unless the function runs SQL given as text on
//! another connection (`SQL_RUNNING_C_FUNCTIONS`, the `dblink` family),
//! which may change anything in this cluster's catalogs too: it changes
//! everything, like a body the analyzer can't read.

use std::cell::RefCell;

use typedpg_pg_query::NodeRef;
use typedpg_pg_query::ast::{self, Node};

use super::functions::RoutineSource;
use super::symbolic::{self, Runner};
use super::triggers::{
    TRIGGER_TYPE_DELETE, TRIGGER_TYPE_INSERT, TRIGGER_TYPE_TRUNCATE, TRIGGER_TYPE_UPDATE,
};
use super::uncertain::Uncertain;
use crate::oid::{PgClassOid, PgProcOid};
use crate::pg_catalog::{PG_PROC_RELID, PgCatalog, ProKind};

thread_local! {
    /// The routines whose effects are being collected: a routine calling
    /// itself, or two calling each other, adds nothing the first visit
    /// doesn't.
    static VISITING: RefCell<Vec<(PgProcOid, bool)>> = const { RefCell::new(Vec::new()) };
}

/// Every write event.
const ANY_WRITE: i32 = TRIGGER_TYPE_INSERT | TRIGGER_TYPE_UPDATE | TRIGGER_TYPE_DELETE;

/// C functions that execute SQL given as text on another connection
/// (contrib `dblink` 1.2, the bundled extension: `dblink(text, …)` and
/// `dblink_exec(text, …)` run their query and return its result;
/// `dblink_open(text, text, …)` declares a cursor for its query;
/// `dblink_send_query(text, text)` sends its query for asynchronous
/// execution). The other `dblink*` functions take no query text
/// (`dblink_fetch`, `dblink_close` and `dblink_get_result` only continue
/// work one of these started; `dblink_connect*`, `dblink_disconnect`,
/// `dblink_cancel_query`, `dblink_build_sql_*`, `dblink_get_pkey`,
/// `dblink_current_query`, `dblink_is_busy`, `dblink_get_connections`,
/// `dblink_error_message`, `dblink_get_notify` and
/// `dblink_fdw_validator` run no query the caller wrote), the bundled
/// extensions' other C functions run none either, and PostgreSQL's own
/// SPI-running built-ins (`query_to_xml` & co.) only run read-only
/// queries: all of those change no catalog. A call of one of these —
/// directly, or from code a migration runs — changes anything: the
/// connection may be to this very database (roles live in the cluster).
const SQL_RUNNING_C_FUNCTIONS: &[&str] =
    &["dblink", "dblink_exec", "dblink_open", "dblink_send_query"];

/// Whether routine `oid` is a C function that runs SQL given as text
/// (see [`SQL_RUNNING_C_FUNCTIONS`]), by its name.
fn runs_sql(interp: &PgCatalog, oid: PgProcOid) -> bool {
    interp.pg_proc.get(&oid).is_some_and(|proc_| {
        SQL_RUNNING_C_FUNCTIONS.contains(&proc_.proname.as_str()) && native(interp, oid)
    })
}

/// What calling routine `oid` may change — any number of times, with any
/// arguments — as a role that is certainly a superuser when `superuser`:
/// into `found`. A `SECURITY DEFINER` body runs as its owner, and one with
/// `SET` clauses may run under another role: neither is taken to act as a
/// superuser (which only keeps more of what it may grant uncertain). An
/// aggregate runs its support functions.
pub(crate) fn routine_effects(
    interp: &PgCatalog,
    oid: PgProcOid,
    superuser: bool,
    found: &mut Uncertain,
) {
    // A C function that runs SQL given as text on another connection
    // (`SQL_RUNNING_C_FUNCTIONS`) may change anything, built-in or not.
    if runs_sql(interp, oid) {
        found.catalog = true;
        return;
    }
    // Built-in routines change no catalog the analyzer models (but for
    // `set_config`, which the statements' classification reads).
    if oid.get() < interp.seed_oid_end {
        return;
    }
    let entered = VISITING.with_borrow_mut(|visiting| {
        if visiting.contains(&(oid, superuser)) {
            return false;
        }
        visiting.push((oid, superuser));
        true
    });
    if !entered {
        return;
    }
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            VISITING.with_borrow_mut(|visiting| visiting.pop());
        }
    }
    let _leave = Leave;
    if interp
        .pg_proc
        .get(&oid)
        .is_some_and(|p| p.prokind == ProKind::Aggregate)
    {
        // Its transition, final, combine, (de)serialization and
        // moving-aggregate functions: what CREATE AGGREGATE recorded it
        // depends on.
        let support: Vec<PgProcOid> = interp
            .iter_pg_depend()
            .filter(|d| {
                d.classid == PG_PROC_RELID
                    && d.objid.get() == oid.get()
                    && d.refclassid == PG_PROC_RELID
            })
            .map(|d| PgProcOid::from_nonzero(d.refobjid.into_nonzero()))
            .collect();
        for function in support {
            routine_effects(interp, function, superuser, found);
        }
        return;
    }
    let Some(body) = interp.routine_bodies.get(&oid) else {
        // A routine whose body the analyzer no longer knows (code it
        // couldn't follow may have redefined it) may do anything.
        if interp.roles.uncertain.routines && !native(interp, oid) {
            found.catalog = true;
        }
        // A SQL-running C function whose body was forgotten was handled
        // above (`runs_sql`).
        return;
    };
    let superuser = superuser && !body.security_definer && !interp.procs_with_config.contains(&oid);
    let runner = Runner {
        superuser,
        catalog: Some(interp),
    };
    match (body.language.as_str(), &body.source) {
        ("plpgsql", RoutineSource::Plpgsql { create_sql }) => {
            super::do_block::plpgsql_effects(interp, create_sql, superuser, found);
        }
        ("sql", RoutineSource::SqlText(text)) => symbolic::classify_sql(text, runner, found),
        ("sql", RoutineSource::SqlStandard(required)) => {
            // Stored analyzed: the routines it runs, the relations it
            // writes (whose triggers fire) — a procedure's statements too.
            for routine in required.routine_oids() {
                routine_effects(interp, routine, superuser, found);
            }
            for relid in required.written_relation_oids() {
                write_effects(
                    interp,
                    relid,
                    ANY_WRITE,
                    None,
                    superuser,
                    found,
                    &mut Vec::new(),
                );
            }
            if let Some(atomic) = &body.atomic_body {
                for stmt in &atomic.statements {
                    symbolic::classify_statement(stmt, runner, found);
                }
            }
        }
        // SQL-running C functions were handled above; every other C or
        // internal function changes no catalog.
        ("c" | "internal", _) => {}
        // PL/Python, PL/Perl and the like: code the analyzer can't read.
        _ => found.catalog = true,
    }
}

/// Whether routine `oid` is written in C or is internal: an extension's or
/// a built-in, taken to change no catalog.
fn native(interp: &PgCatalog, oid: PgProcOid) -> bool {
    interp
        .pg_proc
        .get(&oid)
        .and_then(|p| interp.pg_language.get(&p.prolang))
        .is_some_and(|l| matches!(l.lanname.as_str(), "c" | "internal"))
}

/// What the user code statement `stmt` runs may change (see the module
/// docs): the routines it calls, the triggers and rules of the relations
/// it writes, the event triggers it fires. `superuser`: whether the role
/// running it is certainly a superuser (see
/// [`symbolic::acts_as_superuser`]).
pub(crate) fn statement_calls(
    interp: &PgCatalog,
    stmt: &Node,
    superuser: bool,
    found: &mut Uncertain,
) {
    statement_calls_except(interp, stmt, superuser, &[], found);
}

/// [`statement_calls`], but for the calls `ran` (which the analyzer ran
/// itself).
fn statement_calls_except(
    interp: &PgCatalog,
    stmt: &Node,
    superuser: bool,
    ran: &[*const ast::FuncCall],
    found: &mut Uncertain,
) {
    if !only_defines(stmt) {
        for (node, _) in stmt.nodes() {
            match node {
                NodeRef::FuncCall(call) if !ran.contains(&std::ptr::from_ref(call)) => {
                    symbolic::set_config_effects(call, found);
                    call_effects(interp, &call.funcname, superuser, found);
                }
                // The policies of a relation it reads or writes, which a
                // role row-level security applies to runs (a superuser and
                // the analysis walk bypass them).
                NodeRef::RangeVar(r) if !interp.policies.is_empty() => {
                    for relid in relations_named(interp, r) {
                        policy_effects(interp, relid, superuser, found);
                    }
                }
                NodeRef::InsertStmt(s) => {
                    // ON CONFLICT DO UPDATE updates the conflicting rows.
                    let update = s
                        .on_conflict_clause
                        .as_ref()
                        .is_some_and(|c| c.action == ast::OnConflictAction::OnconflictUpdate);
                    let events = if update {
                        TRIGGER_TYPE_INSERT | TRIGGER_TYPE_UPDATE
                    } else {
                        TRIGGER_TYPE_INSERT
                    };
                    written(
                        interp,
                        s.relation.as_deref(),
                        events,
                        None,
                        superuser,
                        found,
                    );
                }
                NodeRef::UpdateStmt(s) => {
                    let columns: Vec<String> = s
                        .target_list
                        .iter()
                        .filter_map(|t| match t {
                            Some(Node::ResTarget(r)) => Some(r.name.clone()),
                            _ => None,
                        })
                        .collect();
                    written(
                        interp,
                        s.relation.as_deref(),
                        TRIGGER_TYPE_UPDATE,
                        // A column only running the code names may be any.
                        (!columns.iter().any(|c| symbolic::is_unknown_part(c)))
                            .then_some(columns.as_slice()),
                        superuser,
                        found,
                    );
                }
                NodeRef::DeleteStmt(s) => {
                    let relation = s.relation.as_deref();
                    written(
                        interp,
                        relation,
                        TRIGGER_TYPE_DELETE,
                        None,
                        superuser,
                        found,
                    );
                }
                NodeRef::MergeStmt(s) => {
                    written(
                        interp,
                        s.relation.as_deref(),
                        ANY_WRITE,
                        None,
                        superuser,
                        found,
                    );
                }
                NodeRef::CopyStmt(s) if s.is_from => {
                    let relation = s.relation.as_deref();
                    written(
                        interp,
                        relation,
                        TRIGGER_TYPE_INSERT,
                        None,
                        superuser,
                        found,
                    );
                }
                NodeRef::TruncateStmt(s) => {
                    let cascade = s.behavior == ast::DropBehavior::DropCascade;
                    for relation in &s.relations {
                        if let Some(Node::RangeVar(r)) = relation.as_ref() {
                            truncated(interp, r, cascade, superuser, found);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // A prepared statement runs its query.
    if let Node::ExecuteStmt(e) = stmt
        && let Some(prepared) = interp.prepared_statements.get(&e.name)
    {
        let query = prepared.query.clone();
        statement_calls_except(interp, &query, superuser, &[], found);
    }
    // The event triggers a DDL statement fires (ddl_command_start / end,
    // sql_drop, table_rewrite): every one, whatever its event, tags and
    // state.
    let tag = super::cmdtag::command_tag(stmt);
    if !interp.event_triggers.is_empty()
        && super::cmdtag::lookup(tag).is_some_and(|(fires, _)| fires)
    {
        for &(_, function) in interp.event_triggers.iter() {
            routine_effects(interp, function, superuser, found);
        }
    }
}

/// Whether `stmt` only stores the expressions it holds (a routine's body, a
/// view's query, a column default, a materialized view created `WITH NO
/// DATA`, a prepared statement): creating it runs none of them.
fn only_defines(stmt: &Node) -> bool {
    match stmt {
        Node::CreateTableAsStmt(c) => c.into.as_ref().is_some_and(|i| i.skip_data),
        _ => matches!(
            stmt,
            Node::CreateFunctionStmt(_)
                | Node::PrepareStmt(_)
                | Node::ViewStmt(_)
                | Node::RuleStmt(_)
                | Node::CreatePolicyStmt(_)
                | Node::AlterPolicyStmt(_)
                | Node::CreateTrigStmt(_)
                | Node::CreateStmt(_)
                | Node::CreateDomainStmt(_)
                | Node::CompositeTypeStmt(_)
                | Node::DefineStmt(_)
                | Node::CreateCastStmt(_)
        ),
    }
}

/// What a call of the routine named `funcname` may change: every routine
/// of that name the migrations created, in the schema it names or any
/// (every routine, for a name only running the code gives).
fn call_effects(
    interp: &PgCatalog,
    funcname: &[Option<Node>],
    superuser: bool,
    found: &mut Uncertain,
) {
    let names: Vec<&str> = funcname
        .iter()
        .filter_map(|n| super::util::node_string(n.as_ref()))
        .collect();
    match names.as_slice() {
        [name] => named_effects(interp, None, name, superuser, found),
        [schema, name] => named_effects(interp, Some(schema), name, superuser, found),
        [_, schema, name] => named_effects(interp, Some(schema), name, superuser, found),
        _ => {}
    }
}

/// What a call of routine `schema.name` may change (`schema` `None`: in any
/// schema).
fn named_effects(
    interp: &PgCatalog,
    schema: Option<&str>,
    name: &str,
    superuser: bool,
    found: &mut Uncertain,
) {
    if schema == Some("pg_catalog") && !SQL_RUNNING_C_FUNCTIONS.contains(&name) {
        return;
    }
    // A part of a computed string the analyzer doesn't know: any routine.
    let any = symbolic::is_unknown_part(name) || schema.is_some_and(symbolic::is_unknown_part);
    let matches = |oid: &PgProcOid| {
        any || interp.pg_proc.get(oid).is_some_and(|p| {
            p.proname == name
                && schema.is_none_or(|s| interp.namespace_name(p.pronamespace) == Some(s))
        })
    };
    // The routines with a body, and the aggregates (whose support
    // functions have one).
    let mut oids: Vec<PgProcOid> = interp
        .routine_bodies
        .keys()
        .copied()
        .chain(
            interp
                .pg_aggregate
                .keys()
                .copied()
                .filter(|oid| oid.get() >= interp.seed_oid_end),
        )
        .filter(|oid| matches(oid))
        .collect();
    // A routine whose body was forgotten (see [`routine_effects`]).
    if interp.roles.uncertain.routines {
        oids.extend(
            interp
                .pg_proc
                .keys()
                .copied()
                .filter(|oid| oid.get() >= interp.seed_oid_end)
                .filter(|oid| !interp.routine_bodies.contains_key(oid) && matches(oid)),
        );
    }
    oids.sort_unstable();
    oids.dedup();
    for oid in oids {
        routine_effects(interp, oid, superuser, found);
    }
}

/// The relations a statement naming `relation` may write: every relation
/// of that name, in the schema it names or any.
fn relations_named(interp: &PgCatalog, relation: &ast::RangeVar) -> Vec<PgClassOid> {
    let any = symbolic::is_unknown_part(&relation.relname)
        || symbolic::is_unknown_part(&relation.schemaname);
    let mut relids: Vec<PgClassOid> = interp
        .pg_class
        .values()
        .filter(|class| {
            any || (class.relname == relation.relname
                && (relation.schemaname.is_empty()
                    || interp.namespace_name(class.relnamespace)
                        == Some(relation.schemaname.as_str())))
        })
        .map(|class| class.oid)
        .collect();
    relids.sort_unstable();
    relids
}

/// What writing `relation` with `events` (`TRIGGER_TYPE_*` bits; an
/// UPDATE's SET `columns`) may run (see [`write_effects`]).
fn written(
    interp: &PgCatalog,
    relation: Option<&ast::RangeVar>,
    events: i32,
    columns: Option<&[String]>,
    superuser: bool,
    found: &mut Uncertain,
) {
    let Some(relation) = relation else {
        return;
    };
    if interp.triggers.is_empty() && interp.rules.is_empty() {
        return;
    }
    let mut seen = Vec::new();
    for relid in relations_named(interp, relation) {
        write_effects(interp, relid, events, columns, superuser, found, &mut seen);
    }
}

/// What writing relation `relid` with `events` may run: the triggers for
/// those events on it and on the relations its rows may be stored in
/// (partitions, inheritance children) — an `UPDATE OF` trigger only when
/// the SET list (`columns`, `None` when unknown) may name one of its
/// columns — their `WHEN` conditions' routines, the rules for those
/// events and what their actions write, a view's base table's, and what
/// the foreign keys referencing it cascade to the referencing tables.
fn write_effects(
    interp: &PgCatalog,
    relid: PgClassOid,
    events: i32,
    columns: Option<&[String]>,
    superuser: bool,
    found: &mut Uncertain,
    seen: &mut Vec<(PgClassOid, i32)>,
) {
    if seen.contains(&(relid, events)) {
        return;
    }
    seen.push((relid, events));
    let mut relids = super::tables::inherit::all_inheritors(interp, relid);
    if !relids.contains(&relid) {
        relids.push(relid);
    }
    for &rel in &relids {
        // A stored generated column is recomputed on any UPDATE, which PG
        // counts as updating it.
        let recomputed = interp
            .attributes_of(rel)
            .iter()
            .any(|a| a.attgenerated == Some(crate::pg_catalog::AttGenerated::Stored));
        for trigger in interp.triggers.get(&rel).into_iter().flatten() {
            // A disabled trigger (`tgenabled = 'D'`, by `DISABLE
            // TRIGGER`) fires in no session, whatever its role.
            if trigger.state == super::triggers::TriggerState::Disabled
                || trigger.events & events == 0
            {
                continue;
            }
            let update_of_skipped = events == TRIGGER_TYPE_UPDATE
                && !trigger.columns.is_empty()
                && !recomputed
                && columns.is_some_and(|set| !set.iter().any(|c| trigger.columns.contains(c)));
            if update_of_skipped {
                continue;
            }
            routine_effects(interp, trigger.function, superuser, found);
            for &routine in &trigger.when_functions {
                routine_effects(interp, routine, superuser, found);
            }
        }
        rule_effects(interp, rel, events, superuser, found, seen);
        policy_effects(interp, rel, superuser, found);
        // A write through an auto-updatable view writes its base table.
        if let Some(base) = interp.view_updatability.get(&rel).and_then(|u| u.base) {
            write_effects(interp, base, events, None, superuser, found, seen);
        }
        // The rows the foreign keys referencing it cascade to.
        for (referencing, cascaded) in cascades(interp, rel, events) {
            write_effects(interp, referencing, cascaded, None, superuser, found, seen);
        }
    }
}

/// What the row-level security policies of relation `relid` run, when row
/// security may be on for it: the routines their clauses call (by name,
/// and through operators — their `pg_depend` rows).
fn policy_effects(interp: &PgCatalog, relid: PgClassOid, superuser: bool, found: &mut Uncertain) {
    use super::depend::PG_POLICY_RELID;
    if !interp.may_have_row_security(&relid) {
        return;
    }
    for policy in interp.policies.get(&relid).into_iter().flatten() {
        let (using, with_check) = interp.policy_qual(relid, policy);
        for clause in [using, with_check].iter().flatten() {
            for (node, _) in clause.nodes() {
                if let NodeRef::FuncCall(call) = node {
                    symbolic::set_config_effects(call, found);
                    call_effects(interp, &call.funcname, superuser, found);
                }
            }
        }
        let routines: Vec<PgProcOid> = interp
            .iter_pg_depend()
            .filter(|d| {
                d.classid == PG_POLICY_RELID
                    && d.objid == policy.oid
                    && d.refclassid == PG_PROC_RELID
            })
            .map(|d| PgProcOid::from_nonzero(d.refobjid.into_nonzero()))
            .collect();
        for routine in routines {
            routine_effects(interp, routine, superuser, found);
        }
    }
}

/// What the rules on relation `relid` for `events` run: the routines they
/// call (their `pg_depend` rows) and what their actions write.
fn rule_effects(
    interp: &PgCatalog,
    relid: PgClassOid,
    events: i32,
    superuser: bool,
    found: &mut Uncertain,
    seen: &mut Vec<(PgClassOid, i32)>,
) {
    use super::depend::PG_REWRITE_RELID;
    for rule in interp.rules.get(&relid).into_iter().flatten() {
        let fires = match rule.event {
            ast::CmdType::CmdInsert => events & TRIGGER_TYPE_INSERT != 0,
            ast::CmdType::CmdUpdate => events & TRIGGER_TYPE_UPDATE != 0,
            ast::CmdType::CmdDelete => events & TRIGGER_TYPE_DELETE != 0,
            _ => false,
        };
        if !fires {
            continue;
        }
        let routines: Vec<PgProcOid> = interp
            .iter_pg_depend()
            .filter(|d| {
                d.classid == PG_REWRITE_RELID
                    && d.objid == rule.oid
                    && d.refclassid == PG_PROC_RELID
            })
            .map(|d| PgProcOid::from_nonzero(d.refobjid.into_nonzero()))
            .collect();
        for routine in routines {
            routine_effects(interp, routine, superuser, found);
        }
        for (target, _) in &rule.actions {
            write_effects(interp, *target, ANY_WRITE, None, superuser, found, seen);
        }
    }
}

/// The relations whose foreign keys reference `relid` and change rows when
/// it is written with `events` (`ON DELETE` / `ON UPDATE` `CASCADE`, `SET
/// NULL`, `SET DEFAULT`), with the events that writes them.
fn cascades(interp: &PgCatalog, relid: PgClassOid, events: i32) -> Vec<(PgClassOid, i32)> {
    let mut out = Vec::new();
    if events & (TRIGGER_TYPE_DELETE | TRIGGER_TYPE_UPDATE) == 0 {
        return out;
    }
    for c in interp.pg_constraint.values() {
        if c.contype != crate::pg_catalog::ConType::ForeignKey || c.confrelid != Some(relid) {
            continue;
        }
        let (on_update, on_delete, _) = interp
            .fk_details
            .get(&c.oid)
            .map_or(('a', 'a', 's'), |d| d.catalog_codes());
        let mut cascaded = 0;
        if events & TRIGGER_TYPE_DELETE != 0 {
            match on_delete {
                'c' => cascaded |= TRIGGER_TYPE_DELETE,
                'n' | 'd' => cascaded |= TRIGGER_TYPE_UPDATE,
                _ => {}
            }
        }
        if events & TRIGGER_TYPE_UPDATE != 0 && matches!(on_update, 'c' | 'n' | 'd') {
            cascaded |= TRIGGER_TYPE_UPDATE;
        }
        if cascaded != 0 {
            out.push((c.conrelid, cascaded));
        }
    }
    out.sort_unstable();
    out
}

/// What a `TRUNCATE` of `relation` may run: its `TRUNCATE` triggers — and,
/// with `CASCADE`, those of the tables referencing it, recursively.
fn truncated(
    interp: &PgCatalog,
    relation: &ast::RangeVar,
    cascade: bool,
    superuser: bool,
    found: &mut Uncertain,
) {
    let mut todo = relations_named(interp, relation);
    let mut seen = Vec::new();
    let mut done: Vec<PgClassOid> = Vec::new();
    while let Some(relid) = todo.pop() {
        if done.contains(&relid) {
            continue;
        }
        done.push(relid);
        write_effects(
            interp,
            relid,
            TRIGGER_TYPE_TRUNCATE,
            None,
            superuser,
            found,
            &mut seen,
        );
        if cascade {
            todo.extend(
                interp
                    .pg_constraint
                    .values()
                    .filter(|c| {
                        c.contype == crate::pg_catalog::ConType::ForeignKey
                            && c.confrelid == Some(relid)
                    })
                    .map(|c| c.conrelid),
            );
        }
    }
}

/// What PL/pgSQL expression or query `text` (an assignment, a condition, a
/// loop's query) may change through the routines it calls and the
/// relations it writes: parsed as a statement, as an expression, or — an
/// assignment — as its right-hand side, else read for the names called
/// (`name(`).
pub(crate) fn text_calls(interp: &PgCatalog, text: &str, superuser: bool, found: &mut Uncertain) {
    let mut candidates = vec![text.to_owned(), format!("SELECT {text}")];
    if let Some((_, rhs)) = text.split_once(":=") {
        candidates.push(format!("SELECT {rhs}"));
    }
    for sql in candidates {
        if let Ok(parsed) = typedpg_pg_query::parse(&sql) {
            for raw in &parsed.tree.stmts {
                if let Some(stmt) = raw.stmt.as_ref() {
                    statement_calls(interp, stmt, superuser, found);
                }
            }
            return;
        }
    }
    let Ok(scan) = typedpg_pg_query::scan(text) else {
        // A text that doesn't even scan calls what it may.
        named_effects(interp, None, symbolic::UNKNOWN_PART, superuser, found);
        found.catalog = true;
        return;
    };
    let tokens = &scan.tokens;
    let text_of = |i: usize| {
        tokens
            .get(i)
            .and_then(|t| text.get(usize::try_from(t.start).ok()?..usize::try_from(t.end).ok()?))
    };
    let name_of = |i: usize| {
        let t = tokens.get(i)?;
        let identifier = t.token == ast::Token::Ident
            || matches!(
                t.keyword_kind,
                ast::KeywordKind::UnreservedKeyword
                    | ast::KeywordKind::ColNameKeyword
                    | ast::KeywordKind::TypeFuncNameKeyword
            );
        if !identifier {
            return None;
        }
        let raw = text_of(i)?;
        Some(
            match raw.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
                Some(quoted) => quoted.replace("\"\"", "\""),
                None => raw.to_ascii_lowercase(),
            },
        )
    };
    for i in 0..tokens.len() {
        if text_of(i + 1) != Some("(") {
            continue;
        }
        let Some(name) = name_of(i) else {
            continue;
        };
        let schema = (i >= 2 && text_of(i - 1) == Some("."))
            .then(|| name_of(i - 2))
            .flatten();
        // A `set_config` whose setting it can't tell (see
        // [`symbolic::set_config_effects`]).
        if name == "set_config" && schema.as_deref().is_none_or(|s| s == "pg_catalog") {
            found.catalog = true;
        }
        named_effects(interp, schema.as_deref(), &name, superuser, found);
    }
}

/// Record what the user code a migration's statement `stmt` runs may have
/// changed (see the module docs), but for the calls `ran`, which the
/// analyzer ran itself. Whether anything was recorded.
pub(crate) fn record_statement(
    interp: &mut PgCatalog,
    stmt: &Node,
    ran: &[*const ast::FuncCall],
) -> bool {
    let mut found = Uncertain::default();
    let superuser = symbolic::acts_as_superuser(interp);
    statement_calls_except(interp, stmt, superuser, ran, &mut found);
    analyzed_calls(interp, stmt, superuser, ran, &mut found);
    if found.is_empty() {
        return false;
    }
    super::do_block::note(interp, &found);
    true
}

/// What the routines the analysis of query `stmt` finds it runs — through
/// its defaults, constraints, operators, casts, views, policies, triggers
/// and their bodies — may change (see the module docs). The privilege
/// checker walks them as the bootstrap superuser, which every check lets
/// through. Only when the migrations created code that may change
/// anything; not in an extension's script, nor for a `SELECT` whose calls
/// the analyzer ran (it followed their bodies: what the walk would add is
/// what they run).
fn analyzed_calls(
    interp: &PgCatalog,
    stmt: &Node,
    superuser: bool,
    ran: &[*const ast::FuncCall],
    found: &mut Uncertain,
) {
    if !matches!(
        stmt,
        Node::SelectStmt(_)
            | Node::InsertStmt(_)
            | Node::UpdateStmt(_)
            | Node::DeleteStmt(_)
            | Node::MergeStmt(_)
    ) || !ran.is_empty()
        || super::permissions::in_extension_script()
        // A routine code the analyzer couldn't follow may have redefined
        // (its body forgotten) may change anything.
        || !(interp.roles.uncertain.routines
            || interp
                .routine_bodies
                .values()
                .any(|b| !matches!(b.language.as_str(), "c" | "internal")))
    {
        return;
    }
    let (analyzed, required) = crate::privileges::collect(|| {
        crate::resolve::analyze_executed(interp, stmt, || {
            crate::resolve::analyze_raw_node(interp, stmt, &[])
        })
    });
    if analyzed.is_err() {
        return;
    }
    let bootstrap = interp.roles.name(interp.roles.bootstrap).to_owned();
    let (_, reached) =
        crate::privileges::routines_reached(|| interp.check_requirements(&bootstrap, &required));
    for routine in reached {
        routine_effects(interp, routine, superuser, found);
    }
}

/// Whether statement `stmt` names, without a schema, a relation that may be
/// a temporary table code the analyzer couldn't follow created earlier in
/// the transaction (see [`super::uncertain::Uncertain::temporary_tables`]):
/// the temporary schema is searched first.
pub(crate) fn may_name_temporary_table(interp: &PgCatalog, stmt: &Node) -> bool {
    let names = &interp.roles.uncertain.temporary_tables;
    if names.is_empty() {
        return false;
    }
    // The relation a statement creates is not looked up.
    let created: Option<&ast::RangeVar> = match stmt {
        Node::CreateStmt(c) => c.relation.as_deref(),
        Node::ViewStmt(v) => v.view.as_deref(),
        Node::CreateTableAsStmt(c) => c.into.as_ref().and_then(|i| i.rel.as_deref()),
        _ => None,
    };
    stmt.nodes().any(|(node, _)| match node {
        NodeRef::RangeVar(r) => {
            !created.is_some_and(|c| std::ptr::eq(c, r))
                && r.schemaname.is_empty()
                && names.contains(&r.relname)
        }
        NodeRef::DropStmt(d) => d.objects.iter().any(|o| match o {
            Some(Node::List(l)) => {
                matches!(l.items.as_slice(), [Some(Node::String(s))] if names.contains(&s.sval))
            }
            _ => false,
        }),
        _ => false,
    })
}
