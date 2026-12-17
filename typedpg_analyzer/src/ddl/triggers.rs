//! CREATE / DROP TRIGGER. Triggers don't change query types, but PG
//! validates them when they are created (`CreateTriggerFiringOn`) and a
//! trigger depends on its function, so the catalog keeps a minimal record.
//! A row trigger on a partitioned table is cloned to every partition, the
//! ones it has and the ones it gets later (`CloneRowTriggersToPartition`).

use typedpg_pg_query::ast::{self, CreateTrigStmt};

use super::DdlError;
use crate::oid::{PgClassOid, PgProcOid};
use crate::pg_catalog::{PgCatalog, RelKind};

/// A trigger (`pg_trigger`): its name, function and firing kind.
#[derive(Clone, Debug)]
pub(crate) struct Trigger {
    /// `pg_trigger.oid`: the identity `pg_depend` rows name.
    pub(crate) oid: crate::oid::PgGenericOid,
    pub(crate) name: String,
    pub(crate) function: PgProcOid,
    /// `pg_trigger.tgenabled`: when the trigger fires.
    pub(crate) state: TriggerState,
    /// The `TRIGGER_TYPE_INSERT | _DELETE | _UPDATE | _TRUNCATE` bits of
    /// an `INSTEAD OF ... FOR EACH ROW` trigger, else 0 — what the
    /// relcache's `trig_*_instead_row` flags are made of.
    pub(crate) instead_row_events: i32,
    /// A constraint trigger's `pg_constraint.condeferrable`; `None` for a
    /// plain trigger.
    pub(crate) constraint_deferrable: Option<bool>,
    /// Its `pg_constraint.condeferred`: `DEFERRABLE INITIALLY DEFERRED`. A
    /// `DEFERRABLE INITIALLY IMMEDIATE` trigger runs at the end of its
    /// statement unless `SET CONSTRAINTS` defers it.
    pub(crate) constraint_deferred: Option<bool>,
    /// FOR EACH ROW.
    pub(crate) row: bool,
    /// `TRIGGER_TYPE_BEFORE` / `_AFTER` / `_INSTEAD`.
    pub(crate) timing: i32,
    /// `TRIGGER_TYPE_INSERT | _DELETE | _UPDATE | _TRUNCATE` bits.
    pub(crate) events: i32,
    /// `UPDATE OF` columns (`tgattr`), by name.
    pub(crate) columns: Vec<String>,
    /// A constraint trigger's `FROM` relation (`tgconstrrelid`).
    pub(crate) constrrel: Option<PgClassOid>,
    /// The partitioned table whose same-named trigger this one clones
    /// (`tgparentid`).
    pub(crate) parent: Option<PgClassOid>,
    /// `tgqual`: the `WHEN` condition as written, or `None`. It runs for
    /// each row the trigger may see, before the trigger function is called.
    pub(crate) when: Option<typedpg_pg_query::ast::Node>,
    /// A constraint trigger's `pg_constraint` row (`tgconstraint`), which
    /// carries its name — RENAME TRIGGER leaves it.
    pub(crate) constraint: Option<crate::oid::PgConstraintOid>,
    /// The routines the `WHEN` condition runs, resolved at CREATE TRIGGER
    /// (the condition's function calls), which a firing role needs EXECUTE
    /// on — they run as that role.
    pub(crate) when_functions: Vec<PgProcOid>,
    /// The transition tables the trigger names (`REFERENCING`), as
    /// `(name, is_new)`: the rows the statement changed, in scope in the
    /// trigger function's body.
    pub(crate) transition_tables: Vec<(String, bool)>,
}

/// `pg_trigger.tgenabled`: `O` origin (the default), `A` always, `R`
/// replica, `D` disabled. An application's sessions run with
/// `session_replication_role = origin`, so only the first two fire there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TriggerState {
    Origin,
    Always,
    Replica,
    Disabled,
}

impl TriggerState {
    /// Whether the trigger fires in a session with the default
    /// `session_replication_role = origin`.
    pub(crate) fn fires(self) -> bool {
        matches!(self, TriggerState::Origin | TriggerState::Always)
    }
}

impl Trigger {
    /// The relation has an INSTEAD OF row trigger for this event
    /// (`TRIGGER_TYPE_INSERT` / `_UPDATE` / `_DELETE` bits).
    pub(crate) fn is_instead_row_for(&self, event_bit: i32) -> bool {
        self.instead_row_events & event_bit != 0
    }
}

/// `TRIGGER_TYPE_UPDATE` (trigger.h).
pub(crate) const TRIGGER_TYPE_UPDATE: i32 = 1 << 4;

/// `TRIGGER_TYPE_*` bits (trigger.h).
pub(crate) const TRIGGER_TYPE_BEFORE: i32 = 1 << 1;
pub(crate) const TRIGGER_TYPE_INSERT: i32 = 1 << 2;
pub(crate) const TRIGGER_TYPE_DELETE: i32 = 1 << 3;
pub(crate) const TRIGGER_TYPE_TRUNCATE: i32 = 1 << 5;
const TRIGGER_TYPE_INSTEAD: i32 = 1 << 6;
/// `TRIGGER_TYPE_AFTER` is no bit at all.
const TRIGGER_TYPE_AFTER: i32 = 0;

/// The word `pg_get_triggerdef` / the trigger note uses for an event bit.
pub(crate) fn event_word(event_bit: i32) -> &'static str {
    match event_bit {
        TRIGGER_TYPE_INSERT => "INSERT",
        TRIGGER_TYPE_UPDATE => "UPDATE",
        TRIGGER_TYPE_DELETE => "DELETE",
        _ => "TRUNCATE",
    }
}

/// The word `TG_WHEN` holds: `BEFORE`, `AFTER` or `INSTEAD OF`.
pub(crate) fn timing_word(timing: i32) -> &'static str {
    if timing & TRIGGER_TYPE_BEFORE != 0 {
        "BEFORE"
    } else if timing & TRIGGER_TYPE_INSTEAD != 0 {
        "INSTEAD OF"
    } else {
        "AFTER"
    }
}

/// `EnableDisableTrigger` for `ALTER TABLE ... ENABLE / DISABLE TRIGGER
/// name`: the trigger `name` of `relid` fires as `state` from now on — and,
/// when `recurse` (no `ONLY`), so do its clones on a partitioned table's
/// partitions, down every level: PG visits each partition's trigger whose
/// `tgparentid` is the one it just changed, a row trigger's clone.
pub(crate) fn set_trigger_state(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &typedpg_pg_query::ast::AlterTableCmd,
    recurse: bool,
    state: TriggerState,
) -> Result<(), DdlError> {
    if !interp
        .triggers
        .get(&relid)
        .is_some_and(|ts| ts.iter().any(|t| t.name == cmd.name))
    {
        return Err(DdlError::TypeNotFound(format!(
            "trigger \"{}\" for table \"{}\" does not exist",
            cmd.name,
            interp
                .pg_class
                .get(&relid)
                .map_or("", |c| c.relname.as_str())
        )));
    }
    set_states(interp, relid, Some(&cmd.name), state, recurse);
    Ok(())
}

/// `EnableDisableTrigger` for `ENABLE / DISABLE TRIGGER ALL | USER`: every
/// trigger of `relid` fires as `state` — on a partitioned table, with
/// `recurse` (no `ONLY`), the clones of its row triggers too, but not the
/// partitions' own triggers. The analyzer models no internal triggers, so
/// ALL and USER are the same here.
pub(crate) fn set_all_triggers_state(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    state: TriggerState,
    recurse: bool,
) {
    set_states(interp, relid, None, state, recurse);
}

/// `EnableDisableTrigger`: the triggers of `relid` named `name` (every
/// one, for `None`) fire as `state`; with `recurse`, on a partitioned
/// table, so do the clones of the row ones among them on its partitions
/// (`tgparentid`), and theirs in turn.
fn set_states(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    name: Option<&str>,
    state: TriggerState,
    recurse: bool,
) {
    // A relation, and the partitioned parent whose row triggers' clones
    // (by name) are the ones to change there.
    type Clones = Option<(PgClassOid, Vec<String>)>;
    let mut todo: Vec<(PgClassOid, Clones)> = vec![(relid, None)];
    while let Some((rel, clones_of)) = todo.pop() {
        let mut row_names = Vec::new();
        if let Some(triggers) = interp.triggers.get_mut(&rel) {
            for trigger in triggers.iter_mut().filter(|t| match &clones_of {
                None => name.is_none_or(|n| t.name == n),
                Some((parent, names)) => t.parent == Some(*parent) && names.contains(&t.name),
            }) {
                trigger.state = state;
                if trigger.row {
                    row_names.push(trigger.name.clone());
                }
            }
        }
        let partitioned = interp
            .pg_class
            .get(&rel)
            .is_some_and(|c| c.relkind == RelKind::Partitioned);
        if recurse && partitioned && !row_names.is_empty() {
            for part in partitions_of(interp, rel) {
                todo.push((part, Some((rel, row_names.clone()))));
            }
        }
    }
}

/// CreateTriggerFiringOn: the WHEN condition is transformed as a boolean
/// WHERE clause (EXPR_KIND_TRIGGER_WHEN) over the relation as `old` and
/// `new`, and may only reference the row values the trigger has — none
/// for a statement trigger, no OLD for INSERT, no NEW for DELETE, and for a
/// BEFORE trigger no NEW system column nor generated column (their values
/// don't exist yet).
///
/// Returns the routines the condition runs: it is evaluated per row, as
/// the role running the statement, so that role needs EXECUTE on them.
fn check_when_clause(
    interp: &PgCatalog,
    relid: PgClassOid,
    stmt: &CreateTrigStmt,
    when: Option<&typedpg_pg_query::ast::Node>,
) -> Result<Vec<PgProcOid>, DdlError> {
    use crate::expr::{TypeGoal, infer_expr};
    use crate::nullability::NullabilityContext;
    use crate::param_collector::ParamCollector;
    use crate::qualified_name::QualifiedName;
    use crate::scope::Scope;

    let unsupported = |e: crate::error::AnalyzeError| DdlError::UnsupportedDdl(e.to_string());
    super::expr_kind::check_expr_kind(interp, when, super::expr_kind::ExprKind::TriggerWhen)?;
    crate::resolve::check_no_srf_in_clause(when, interp, "trigger WHEN conditions")
        .map_err(unsupported)?;
    let Some(class) = interp.pg_class.get(&relid) else {
        return Ok(Vec::new());
    };
    let nspname = interp
        .namespace_name(class.relnamespace)
        .unwrap_or("public")
        .to_owned();
    let attrs = interp.attributes_of(relid).to_vec();
    let mut scope = Scope::default();
    for alias in ["old", "new"] {
        scope.add_dml_target(
            interp,
            alias,
            QualifiedName::new(nspname.clone(), class.relname.clone()),
            &attrs,
        );
    }
    let null_ctx = NullabilityContext::default();
    let mut params = ParamCollector::default();
    // The condition's functions and operators run per row as the role
    // running the statement.
    // PG prepares the WHEN expression whole (an `ExecInitFunc` for every
    // function in it, even one a short-circuit later skips): no branch of
    // it is dropped for the check.
    let (result, routines) = crate::privileges::collect(|| {
        crate::privileges::all_code_checked(|| {
            infer_expr(
                when,
                crate::expr::Ctx::new(&scope, &null_ctx, interp),
                &mut params,
                TypeGoal::NONE,
            )
            .and_then(|r| {
                r.check_unknown_value_coercion(
                    crate::pg_catalog::oid::BOOL,
                    crate::coerce::CoercionContext::Assignment,
                    interp,
                    when,
                )?;
                Ok(r)
            })
        })
    });
    let result = result.map_err(unsupported)?;
    // transformWhereClause: coerce_to_boolean.
    if !crate::coerce::coerces_to_boolean(result.type_oid, interp) {
        return Err(DdlError::UnsupportedDdl(format!(
            "argument of WHEN must be type boolean, not type {}",
            super::util::format_type_for_message(interp, result.type_oid)
        )));
    }

    let before = stmt.timing & TRIGGER_TYPE_BEFORE != 0;
    let has_generated = attrs.iter().any(|a| a.attgenerated.is_some());
    let Some(inner) = when else {
        return Ok(routines.routine_oids());
    };
    // `(new).col` is the column `col` of NEW (transformIndirection).
    let selections = super::util::whole_row_selections(
        when,
        &|n| (n == "old" || n == "new") && !attrs.iter().any(|a| a.attname == n),
        &|f| attrs.iter().any(|a| a.attname == f) || super::util::is_system_column(f),
    );
    for (n, ..) in inner.nodes() {
        let typedpg_pg_query::NodeRef::ColumnRef(cr) = n else {
            continue;
        };
        let fields: Vec<Option<&str>> = cr
            .fields
            .iter()
            .map(|n| super::util::node_string(n.as_ref()))
            .collect();
        let selected = selections
            .iter()
            .find(|(r, _)| std::ptr::eq(*r, cr))
            .map(|&(_, f)| f);
        let (varno, column) = match fields.as_slice() {
            [Some(rel)] if selected.is_some() => (*rel, selected),
            // `old` / `new` as a whole row, `old.*`, `old.col`.
            [Some(rel)]
                if (*rel == "old" || *rel == "new") && !attrs.iter().any(|a| a.attname == *rel) =>
            {
                (*rel, None)
            }
            [Some(rel), rest] if *rel == "old" || *rel == "new" => (*rel, *rest),
            // An unqualified column is ambiguous between OLD and NEW; the
            // analysis above reported it.
            _ => continue,
        };
        if !stmt.row {
            return Err(DdlError::Parse(
                "statement trigger's WHEN condition cannot reference column values".into(),
            ));
        }
        if varno == "old" {
            if stmt.events & TRIGGER_TYPE_INSERT != 0 {
                return Err(DdlError::Parse(
                    "INSERT trigger's WHEN condition cannot reference OLD values".into(),
                ));
            }
            continue;
        }
        if stmt.events & TRIGGER_TYPE_DELETE != 0 {
            return Err(DdlError::Parse(
                "DELETE trigger's WHEN condition cannot reference NEW values".into(),
            ));
        }
        if !before {
            continue;
        }
        match column {
            None => {
                if has_generated {
                    return Err(DdlError::Parse(
                        "BEFORE trigger's WHEN condition cannot reference NEW generated columns \
                         (A whole-row reference is used and the table contains generated \
                         columns.)"
                            .into(),
                    ));
                }
            }
            Some(col) => match attrs.iter().find(|a| a.attname == col) {
                Some(attr) if attr.attgenerated.is_some() => {
                    return Err(DdlError::Parse(format!(
                        "BEFORE trigger's WHEN condition cannot reference NEW generated columns \
                         (Column \"{col}\" is a generated column.)"
                    )));
                }
                Some(_) => {}
                None if crate::pg_catalog::SYSTEM_COLUMNS
                    .iter()
                    .any(|(n, ..)| *n == col) =>
                {
                    return Err(DdlError::UnsupportedDdl(
                        "BEFORE trigger's WHEN condition cannot reference NEW system columns"
                            .into(),
                    ));
                }
                None => {}
            },
        }
    }
    Ok(routines.routine_oids())
}

/// `CREATE [OR REPLACE] [CONSTRAINT] TRIGGER` (CreateTriggerFiringOn).
pub fn create_trigger(interp: &mut PgCatalog, stmt: &CreateTrigStmt) -> Result<(), DdlError> {
    let Some(rv) = stmt.relation.as_ref() else {
        return Ok(());
    };
    let (_, relid) = super::util::lookup_table(interp, rv)?;
    let Some(class) = interp.pg_class.get(&relid).cloned() else {
        return Ok(());
    };
    check_relkind(interp, relid, stmt)?;
    // A constraint trigger's FROM relation.
    let constrrel = match stmt.constrrel.as_ref() {
        Some(rv) if stmt.isconstraint => Some(super::util::lookup_relation(interp, rv)?.1),
        _ => None,
    };
    check_firing(stmt)?;
    check_transition_tables(interp, relid, &class, stmt)?;
    let when_functions = match stmt.when_clause.as_ref() {
        Some(when) => check_when_clause(interp, relid, stmt, Some(when))?,
        None => Vec::new(),
    };
    let transition_tables = transition_table_names(stmt);

    // The function takes no declared arguments (the trigger's arguments go
    // through TG_ARGV) and must return `trigger`.
    let parts: Vec<&str> = stmt
        .funcname
        .iter()
        .filter_map(|n| super::util::node_string(n.as_ref()))
        .collect();
    let (schema, name) = match parts.as_slice() {
        [name] => (None, *name),
        [schema, name] => (Some(*schema), *name),
        _ => return Ok(()),
    };
    // LookupFuncName: a qualified name's schema must exist.
    if let Some(schema) = schema {
        super::util::existing_namespace(interp, schema)?;
    }
    let Some((_, function)) =
        super::alter::find_proc(interp, schema, name, &|p| p.proargtypes.is_empty())
    else {
        return Err(DdlError::TypeNotFound(format!(
            "function {}() does not exist",
            parts.join(".")
        )));
    };
    let returns_trigger = interp
        .pg_proc
        .get(&function)
        .and_then(|p| interp.pg_type.get(&p.prorettype))
        .is_some_and(|t| t.typname == "trigger");
    if !returns_trigger {
        return Err(DdlError::Parse(format!(
            "function {} must return type trigger",
            parts.join(".")
        )));
    }

    let columns: Vec<String> = stmt
        .columns
        .iter()
        .filter_map(|n| super::util::node_string(n.as_ref()))
        .map(str::to_owned)
        .collect();
    let trigger = Trigger {
        oid: crate::ddl::depend::PENDING_OID,
        name: stmt.trigname.clone(),
        function,
        state: TriggerState::Origin,
        instead_row_events: if stmt.timing & TRIGGER_TYPE_INSTEAD != 0 && stmt.row {
            stmt.events
        } else {
            0
        },
        constraint_deferrable: stmt.isconstraint.then_some(stmt.deferrable),
        constraint_deferred: stmt.isconstraint.then_some(stmt.initdeferred),
        row: stmt.row,
        timing: stmt.timing,
        events: stmt.events,
        columns,
        constrrel,
        parent: None,
        when: stmt.when_clause.as_ref().cloned(),
        constraint: None,
        when_functions,
        transition_tables,
    };
    install(interp, relid, trigger, stmt.replace, false)
}

/// The transition tables a trigger names (`REFERENCING NEW TABLE AS ...`),
/// as `(name, is_new)`.
fn transition_table_names(stmt: &CreateTrigStmt) -> Vec<(String, bool)> {
    stmt.transition_rels
        .iter()
        .filter_map(|rel| match rel.as_ref()? {
            ast::Node::TriggerTransition(tt) => Some((tt.name.clone(), tt.is_new)),
            _ => None,
        })
        .collect()
}

/// CreateTriggerFiringOn's relation checks, which it also makes on each
/// partition a trigger is cloned to.
fn check_relkind(
    interp: &PgCatalog,
    relid: PgClassOid,
    stmt: &CreateTrigStmt,
) -> Result<(), DdlError> {
    let Some(class) = interp.pg_class.get(&relid) else {
        return Ok(());
    };
    let before_or_after = matches!(stmt.timing, TRIGGER_TYPE_BEFORE | TRIGGER_TYPE_AFTER);
    let relname = &class.relname;
    let err = |msg: String| Err(DdlError::Parse(msg));
    match class.relkind {
        RelKind::Table | RelKind::Partitioned if !before_or_after => {
            return err(format!(
                "\"{relname}\" is a table (Tables cannot have INSTEAD OF triggers.)"
            ));
        }
        RelKind::Partitioned if stmt.row && !stmt.transition_rels.is_empty() => {
            return err(format!(
                "\"{relname}\" is a partitioned table (ROW triggers with transition tables \
                 are not supported on partitioned tables.)"
            ));
        }
        RelKind::View if !before_or_after => {}
        RelKind::View if stmt.row => {
            return err(format!(
                "\"{relname}\" is a view (Views cannot have row-level BEFORE or AFTER \
                 triggers.)"
            ));
        }
        RelKind::View if stmt.events & TRIGGER_TYPE_TRUNCATE != 0 => {
            return err(format!(
                "\"{relname}\" is a view (Views cannot have TRUNCATE triggers.)"
            ));
        }
        RelKind::ForeignTable if !before_or_after => {
            return err(format!(
                "\"{relname}\" is a foreign table (Foreign tables cannot have INSTEAD OF \
                 triggers.)"
            ));
        }
        RelKind::ForeignTable if stmt.isconstraint => {
            return err(format!(
                "\"{relname}\" is a foreign table (Foreign tables cannot have constraint \
                 triggers.)"
            ));
        }
        RelKind::Table | RelKind::Partitioned | RelKind::View | RelKind::ForeignTable => {}
        kind => {
            return err(format!(
                "relation \"{relname}\" cannot have triggers (This operation is not supported \
                 for {}.)",
                kind.plural()
            ));
        }
    }
    crate::ddl::util::check_not_system_class(interp, relid)?;
    Ok(())
}

/// CreateTriggerFiringOn: what the trigger type allows.
fn check_firing(stmt: &CreateTrigStmt) -> Result<(), DdlError> {
    let unsupported = |msg: &str| Err(DdlError::UnsupportedDdl(msg.to_owned()));
    if stmt.row && stmt.events & TRIGGER_TYPE_TRUNCATE != 0 {
        return unsupported("TRUNCATE FOR EACH ROW triggers are not supported");
    }
    if stmt.timing & TRIGGER_TYPE_INSTEAD != 0 {
        if !stmt.row {
            return unsupported("INSTEAD OF triggers must be FOR EACH ROW");
        }
        if stmt.when_clause.is_some() {
            return unsupported("INSTEAD OF triggers cannot have WHEN conditions");
        }
        if !stmt.columns.is_empty() {
            return unsupported("INSTEAD OF triggers cannot have column lists");
        }
    }
    Ok(())
}

/// CreateTriggerFiringOn: the REFERENCING clause's transition tables.
fn check_transition_tables(
    interp: &PgCatalog,
    relid: PgClassOid,
    class: &crate::pg_catalog::PgClass,
    stmt: &CreateTrigStmt,
) -> Result<(), DdlError> {
    let relname = &class.relname;
    let mut old_name: Option<&str> = None;
    let mut new_name: Option<&str> = None;
    for rel in &stmt.transition_rels {
        let Some(ast::Node::TriggerTransition(tt)) = rel.as_ref() else {
            continue;
        };
        let unsupported = |msg: String| Err(DdlError::UnsupportedDdl(msg));
        let definition = |msg: &str| Err(DdlError::Parse(msg.to_owned()));
        if !tt.is_table {
            return unsupported(
                "ROW variable naming in the REFERENCING clause is not supported (Use OLD \
                 TABLE or NEW TABLE for naming transition tables.)"
                    .into(),
            );
        }
        match class.relkind {
            RelKind::ForeignTable => {
                return unsupported(format!(
                    "\"{relname}\" is a foreign table (Triggers on foreign tables cannot have \
                     transition tables.)"
                ));
            }
            RelKind::View => {
                return unsupported(format!(
                    "\"{relname}\" is a view (Triggers on views cannot have transition \
                     tables.)"
                ));
            }
            _ => {}
        }
        if stmt.row {
            let parents: Vec<PgClassOid> = interp
                .pg_inherits
                .iter()
                .filter(|i| i.inhrelid == relid)
                .map(|i| i.inhparent)
                .collect();
            if interp.partition_bounds.contains_key(&relid) {
                return unsupported(
                    "ROW triggers with transition tables are not supported on partitions".into(),
                );
            }
            if !parents.is_empty() {
                return unsupported(
                    "ROW triggers with transition tables are not supported on inheritance \
                     children"
                        .into(),
                );
            }
        }
        if stmt.timing != TRIGGER_TYPE_AFTER {
            return definition("transition table name can only be specified for an AFTER trigger");
        }
        if stmt.events & TRIGGER_TYPE_TRUNCATE != 0 {
            return unsupported(
                "TRUNCATE triggers with transition tables are not supported".into(),
            );
        }
        let events = [
            TRIGGER_TYPE_INSERT,
            TRIGGER_TYPE_UPDATE,
            TRIGGER_TYPE_DELETE,
        ]
        .iter()
        .filter(|&&e| stmt.events & e != 0)
        .count();
        if events != 1 {
            return unsupported(
                "transition tables cannot be specified for triggers with more than one event"
                    .into(),
            );
        }
        if !stmt.columns.is_empty() {
            return unsupported(
                "transition tables cannot be specified for triggers with column lists".into(),
            );
        }
        if tt.is_new {
            if stmt.events & (TRIGGER_TYPE_INSERT | TRIGGER_TYPE_UPDATE) == 0 {
                return definition(
                    "NEW TABLE can only be specified for an INSERT or UPDATE trigger",
                );
            }
            if new_name.is_some() {
                return definition("NEW TABLE cannot be specified multiple times");
            }
            new_name = Some(&tt.name);
        } else {
            if stmt.events & (TRIGGER_TYPE_DELETE | TRIGGER_TYPE_UPDATE) == 0 {
                return definition(
                    "OLD TABLE can only be specified for a DELETE or UPDATE trigger",
                );
            }
            if old_name.is_some() {
                return definition("OLD TABLE cannot be specified multiple times");
            }
            old_name = Some(&tt.name);
        }
    }
    if old_name.is_some() && old_name == new_name {
        return Err(DdlError::Parse(
            "OLD TABLE name and NEW TABLE name cannot be the same".into(),
        ));
    }
    Ok(())
}

/// The rest of CreateTriggerFiringOn, for a validated trigger on `relid`:
/// the name check against the relation's triggers, the `UPDATE OF`
/// columns, and — for a row trigger on a partitioned table — the clone on
/// each partition. `in_partition`: `trigger` is such a clone.
fn install(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    trigger: Trigger,
    replace: bool,
    in_partition: bool,
) -> Result<(), DdlError> {
    let relname = interp
        .pg_class
        .get(&relid)
        .map(|c| c.relname.clone())
        .unwrap_or_default();
    let existing = interp
        .triggers
        .get(&relid)
        .and_then(|ts| ts.iter().position(|t| t.name == trigger.name));
    if let Some(at) = existing {
        let old = &interp.triggers[&relid][at];
        if !replace {
            return Err(DdlError::DuplicateObject(format!(
                "trigger \"{}\" for relation \"{relname}\" already exists",
                trigger.name
            )));
        }
        if old.parent.is_some() && !in_partition {
            return Err(DdlError::DuplicateObject(format!(
                "trigger \"{}\" for relation \"{relname}\" is an internal or a child trigger",
                trigger.name
            )));
        }
        if old.constraint_deferrable.is_some() {
            return Err(DdlError::DuplicateObject(format!(
                "trigger \"{}\" for relation \"{relname}\" is a constraint trigger",
                trigger.name
            )));
        }
    }
    // The column list: existing user columns, each once.
    for (i, column) in trigger.columns.iter().enumerate() {
        if interp.attribute_by_name(relid, column).is_none() {
            return Err(DdlError::Parse(format!(
                "column \"{column}\" of relation \"{relname}\" does not exist"
            )));
        }
        if trigger.columns[..i].contains(column) {
            return Err(DdlError::Parse(format!(
                "column \"{column}\" specified more than once"
            )));
        }
    }
    let clone_to_partitions =
        trigger.row && interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Partitioned);
    let clone = trigger.clone();
    // A replaced trigger keeps its identity; a new one (a partition's clone
    // too) gets its own.
    let oid = match existing {
        Some(at) => interp.triggers[&relid][at].oid,
        None => crate::oid::PgGenericOid::from_nonzero(interp.alloc_oid()?),
    };
    // CreateTriggerFiringOn: a constraint trigger's pg_constraint row, under
    // its name — which no constraint of the relation may have (the unique
    // index on conrelid, contypid, conname).
    let constraint = match existing {
        Some(at) => interp.triggers[&relid][at].constraint,
        None if trigger.constraint_deferrable.is_some() => {
            if interp
                .pg_constraint
                .values()
                .any(|c| c.conrelid == relid && c.conname == trigger.name)
            {
                return Err(DdlError::DuplicateObject(
                    "duplicate key value violates unique constraint \
                     \"pg_constraint_conrelid_contypid_conname_index\""
                        .into(),
                ));
            }
            let con = crate::oid::PgConstraintOid::from_nonzero(interp.alloc_oid()?);
            interp.insert_pg_constraint(crate::pg_catalog::PgConstraint {
                oid: con,
                conname: trigger.name.clone(),
                conrelid: relid,
                contype: crate::pg_catalog::ConType::Trigger,
                conkey: Vec::new(),
                confrelid: None,
                confkey: Vec::new(),
                conislocal: true,
                coninhcount: 0,
                conenforced: true,
                convalidated: true,
                connoinherit: true,
                conperiod: false,
            });
            Some(con)
        }
        None => None,
    };
    let trigger = Trigger {
        oid,
        constraint,
        ..trigger
    };
    let triggers = interp.triggers.entry(relid).or_default();
    match existing {
        Some(at) => triggers[at] = trigger,
        None => triggers.push(trigger),
    }
    if clone_to_partitions {
        for part in partitions_of(interp, relid) {
            clone_trigger(interp, relid, part, &clone, replace)?;
        }
    }
    Ok(())
}

/// The partitions of `relid`.
fn partitions_of(interp: &PgCatalog, relid: PgClassOid) -> Vec<PgClassOid> {
    interp
        .pg_inherits
        .iter()
        .filter(|i| i.inhparent == relid)
        .map(|i| i.inhrelid)
        .collect()
}

/// Create the clone of row trigger `trigger` of partitioned table `parent`
/// on its partition `part`.
fn clone_trigger(
    interp: &mut PgCatalog,
    parent: PgClassOid,
    part: PgClassOid,
    trigger: &Trigger,
    replace: bool,
) -> Result<(), DdlError> {
    let stmt = CreateTrigStmt {
        trigname: trigger.name.clone(),
        isconstraint: trigger.constraint_deferrable.is_some(),
        row: true,
        timing: trigger.timing,
        events: trigger.events,
        ..Default::default()
    };
    check_relkind(interp, part, &stmt)?;
    install(
        interp,
        part,
        Trigger {
            parent: Some(parent),
            ..trigger.clone()
        },
        replace,
        true,
    )
}

/// CloneRowTriggersToPartition: a new partition (CREATE TABLE ... PARTITION
/// OF, ATTACH PARTITION) gets a clone of each row trigger of its parent.
pub(crate) fn clone_row_triggers_to_partition(
    interp: &mut PgCatalog,
    parent: PgClassOid,
    part: PgClassOid,
) -> Result<(), DdlError> {
    let row_triggers: Vec<Trigger> = interp
        .triggers
        .get(&parent)
        .into_iter()
        .flatten()
        .filter(|t| t.row)
        .cloned()
        .collect();
    for trigger in &row_triggers {
        clone_trigger(interp, parent, part, trigger, false)?;
    }
    Ok(())
}

/// DropClonedTriggersFromPartition (DETACH PARTITION): the partition's
/// clones go, but for those of constraint triggers with a FROM relation.
pub(crate) fn drop_cloned_triggers(interp: &mut PgCatalog, part: PgClassOid) {
    if let Some(triggers) = interp.triggers.get_mut(&part) {
        triggers.retain(|t| t.parent.is_none() || t.constrrel.is_some());
    }
    prune_trigger_constraints(interp, part);
}

/// Drop the `pg_constraint` rows of `relid`'s constraint triggers that are
/// gone: a constraint trigger's row goes with it.
pub(crate) fn prune_trigger_constraints(interp: &mut PgCatalog, relid: PgClassOid) {
    let live: Vec<crate::oid::PgConstraintOid> = interp
        .triggers
        .get(&relid)
        .into_iter()
        .flatten()
        .filter_map(|t| t.constraint)
        .collect();
    let gone: Vec<crate::oid::PgConstraintOid> = interp
        .pg_constraint
        .values()
        .filter(|c| {
            c.conrelid == relid
                && c.contype == crate::pg_catalog::ConType::Trigger
                && !live.contains(&c.oid)
        })
        .map(|c| c.oid)
        .collect();
    for oid in gone {
        interp.pg_constraint.remove(&oid);
    }
}

/// Remove trigger `name` of `relid` and, recursively, its clones.
pub(crate) fn remove_with_clones(interp: &mut PgCatalog, relid: PgClassOid, name: &str) {
    if let Some(triggers) = interp.triggers.get_mut(&relid) {
        let dropped = triggers.iter().find(|t| t.name == name).map(|t| t.oid);
        triggers.retain(|t| t.name != name);
        if let Some(oid) = dropped {
            interp.remove_dependencies_of(super::depend::PG_TRIGGER_RELID, oid);
        }
        prune_trigger_constraints(interp, relid);
    }
    for part in partitions_of(interp, relid) {
        if interp
            .triggers
            .get(&part)
            .is_some_and(|ts| ts.iter().any(|t| t.name == name && t.parent == Some(relid)))
        {
            remove_with_clones(interp, part, name);
        }
    }
}

/// `DROP TRIGGER [IF EXISTS] name ON table`.
pub(crate) fn drop_trigger(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
) -> Result<(), DdlError> {
    let Some(ast::Node::List(list)) = obj_node else {
        return Ok(());
    };
    let parts: Vec<String> = list
        .items
        .iter()
        .filter_map(|n| super::util::node_string(n.as_ref()))
        .map(str::to_owned)
        .collect();
    let Some((trigname, rel)) = parts.split_last() else {
        return Ok(());
    };
    let rv = typedpg_pg_query::ast::RangeVar {
        schemaname: if rel.len() == 2 {
            rel[0].clone()
        } else {
            String::new()
        },
        relname: rel.last().cloned().unwrap_or_default(),
        inh: true,
        ..Default::default()
    };
    let relid: PgClassOid = match super::util::lookup_relation(interp, &rv) {
        Ok((_, oid)) => oid,
        // get_object_address_relobject: a missing relation (or schema) is
        // skipped with a notice under IF EXISTS.
        Err(_) if missing_ok => return Ok(()),
        Err(e) => return Err(e),
    };
    // table_openrv_extended: IF EXISTS skips a missing relation, not an
    // index.
    super::util::table_open_check(interp, relid, &rv.relname)?;
    let relname = rv.relname.clone();
    let Some(trigger) = interp
        .triggers
        .get(&relid)
        .and_then(|ts| ts.iter().find(|t| &t.name == trigname))
    else {
        if missing_ok {
            return Ok(());
        }
        return Err(DdlError::TypeNotFound(format!(
            "trigger \"{trigname}\" for table \"{relname}\" does not exist"
        )));
    };
    // A clone depends on its parent's trigger (DEPENDENCY_PARTITION_PRI).
    if let Some(parent) = trigger.parent {
        // The tables named as getObjectDescription does (quoted when they
        // need it).
        let table = super::depend::relation_display_name(interp, relid);
        let parent_name = super::depend::relation_display_name(interp, parent);
        return Err(DdlError::DependencyError(format!(
            "cannot drop trigger {trigname} on table {table} because trigger {trigname} on \
             table {parent_name} requires it (You can drop trigger {trigname} on table \
             {parent_name} instead.)"
        )));
    }
    remove_with_clones(interp, relid, trigname);
    Ok(())
}

/// The triggers (as `(relation, name)`) that run function `proc`.
pub(crate) fn triggers_using_function(
    interp: &PgCatalog,
    proc: PgProcOid,
) -> Vec<(PgClassOid, String)> {
    interp
        .triggers
        .iter()
        .flat_map(|(&relid, ts)| {
            ts.iter()
                .filter(move |t| t.function == proc)
                .map(move |t| (relid, t.name.clone()))
        })
        .collect()
}

/// `ALTER TRIGGER name ON table RENAME TO new` (renametrig).
pub(crate) fn rename_trigger(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::RenameStmt,
) -> Result<(), DdlError> {
    let Some(rv) = stmt.relation.as_ref() else {
        return Ok(());
    };
    let relid = match super::util::lookup_relation(interp, rv) {
        Ok((_, oid)) => oid,
        Err(_) if stmt.missing_ok => return Ok(()),
        Err(e) => return Err(e),
    };
    // RangeVarCallbackForRenameTrigger.
    if let Some(class) = interp.pg_class.get(&relid) {
        if !matches!(
            class.relkind,
            RelKind::Table | RelKind::Partitioned | RelKind::View | RelKind::ForeignTable
        ) {
            return Err(DdlError::Parse(format!(
                "relation \"{}\" cannot have triggers (This operation is not supported for {}.)",
                rv.relname,
                class.relkind.plural()
            )));
        }
        crate::ddl::util::check_not_system_class(interp, relid)?;
    }
    let Some(trigger) = interp
        .triggers
        .get(&relid)
        .and_then(|ts| ts.iter().find(|t| t.name == stmt.subname))
    else {
        return Err(DdlError::TypeNotFound(format!(
            "trigger \"{}\" for table \"{}\" does not exist",
            stmt.subname, rv.relname
        )));
    };
    // A partition's trigger is named after its parent's.
    if let Some(parent) = trigger.parent {
        let parent_name = interp
            .pg_class
            .get(&parent)
            .map(|c| c.relname.clone())
            .unwrap_or_default();
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot rename trigger \"{}\" on table \"{}\" (Rename the trigger on the \
             partitioned table \"{parent_name}\" instead.)",
            stmt.subname, rv.relname
        )));
    }
    rename_with_clones(interp, relid, &stmt.subname, &stmt.newname)
}

/// renametrig_internal on `relid`, then renametrig_partition on its
/// partitions' clones.
fn rename_with_clones(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    old: &str,
    new: &str,
) -> Result<(), DdlError> {
    if old == new {
        return Ok(());
    }
    let relname = interp
        .pg_class
        .get(&relid)
        .map(|c| c.relname.clone())
        .unwrap_or_default();
    let triggers = interp.triggers.entry(relid).or_default();
    if triggers.iter().any(|t| t.name == new) {
        return Err(DdlError::DuplicateObject(format!(
            "trigger \"{new}\" for relation \"{relname}\" already exists"
        )));
    }
    if let Some(t) = triggers.iter_mut().find(|t| t.name == old) {
        t.name = new.to_owned();
    }
    for part in partitions_of(interp, relid) {
        if interp
            .triggers
            .get(&part)
            .is_some_and(|ts| ts.iter().any(|t| t.name == old && t.parent == Some(relid)))
        {
            rename_with_clones(interp, part, old, new)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `tgenabled` of every trigger named `name`, by relation name, sorted.
    fn states(db: &PgCatalog, name: &str) -> Vec<(String, TriggerState)> {
        let mut out: Vec<_> = db
            .triggers
            .iter()
            .flat_map(|(rel, ts)| {
                let relname = db.pg_class.get(rel).map(|c| c.relname.clone());
                ts.iter()
                    .filter(|t| t.name == name)
                    .map(move |t| (relname.clone().unwrap_or_default(), t.state))
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    const SCHEMA: &str = "
        CREATE TABLE p (id int NOT NULL, v int NOT NULL) PARTITION BY LIST (id);
        CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1, 2) PARTITION BY LIST (id);
        CREATE TABLE p1a PARTITION OF p1 FOR VALUES IN (1, 2);
        CREATE TABLE p2 PARTITION OF p FOR VALUES IN (3);
        CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$;
        CREATE TRIGGER trg BEFORE INSERT ON p FOR EACH ROW EXECUTE FUNCTION f();
        CREATE TRIGGER other BEFORE INSERT ON p FOR EACH ROW EXECUTE FUNCTION f();";

    fn all(state: TriggerState) -> Vec<(String, TriggerState)> {
        ["p", "p1", "p1a", "p2"]
            .map(|r| (r.to_owned(), state))
            .to_vec()
    }

    /// What PostgreSQL 19's `pg_trigger.tgenabled` says after each command:
    /// the named form reaches every partition's clone, down every level,
    /// unless ONLY is written; the other triggers keep their state.
    #[test]
    fn named_enable_disable_reaches_the_partitions_clones() {
        use TriggerState::*;
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(SCHEMA).unwrap();
        for (sql, state) in [
            ("ALTER TABLE p DISABLE TRIGGER trg;", Disabled),
            ("ALTER TABLE p ENABLE TRIGGER trg;", Origin),
            ("ALTER TABLE p ENABLE REPLICA TRIGGER trg;", Replica),
            ("ALTER TABLE p ENABLE ALWAYS TRIGGER trg;", Always),
            ("ALTER TABLE p ENABLE TRIGGER trg;", Origin),
        ] {
            db.apply_sql(sql).unwrap();
            assert_eq!(states(&db, "trg"), all(state), "{sql}");
            assert_eq!(states(&db, "other"), all(Origin), "{sql}");
        }

        // ONLY: the partitioned table alone.
        db.apply_sql("ALTER TABLE ONLY p DISABLE TRIGGER trg;")
            .unwrap();
        let mut only = all(Origin);
        only[0].1 = Disabled;
        assert_eq!(states(&db, "trg"), only);

        // ALL and USER still recurse.
        db.apply_sql("ALTER TABLE p DISABLE TRIGGER ALL;").unwrap();
        assert_eq!(states(&db, "trg"), all(Disabled));
        db.apply_sql("ALTER TABLE p ENABLE TRIGGER USER;").unwrap();
        assert_eq!(states(&db, "other"), all(Origin));

        // A partition created or attached later clones the disabled state.
        db.apply_sql(
            "ALTER TABLE p DISABLE TRIGGER trg;
             CREATE TABLE p3 PARTITION OF p FOR VALUES IN (4);
             CREATE TABLE p4 (id int NOT NULL, v int NOT NULL);
             ALTER TABLE p ATTACH PARTITION p4 FOR VALUES IN (5);",
        )
        .unwrap();
        let later = states(&db, "trg");
        assert!(
            later.iter().all(|(_, s)| *s == Disabled) && later.len() == 6,
            "{later:?}"
        );
        assert_eq!(states(&db, "other").len(), 6);
        assert!(states(&db, "other").iter().all(|(_, s)| *s == Origin));
    }
}
