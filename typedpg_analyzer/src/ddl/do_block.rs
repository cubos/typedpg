//! Running a `DO` block (ExecuteDoStmt → plpgsql_inline_handler) as far
//! as it can be known statically.
//!
//! The analyzer has no PL/pgSQL interpreter. It runs the block's statements
//! in order for as long as what they do is certain: SQL statements that
//! don't read the block's variables, `EXECUTE` of a string whose value it
//! knows, `PERFORM`, `RAISE`, assignments, nested `BEGIN ... END` blocks,
//! `RETURN`, an `IF`, `CASE` or `EXIT WHEN` whose condition it can decide,
//! and loops, iteration by iteration: `LOOP`, `WHILE`, `FOR i IN 1..3`,
//! `FOREACH x [SLICE n] IN ARRAY <known array>`, `FOR r IN SELECT * FROM
//! (VALUES ...)`.
//!
//! A variable has the values it may hold ([`super::symbolic`]), and an
//! expression gives, for each, what [`crate::eval`] says: what it folds is
//! computed there, the errors included. An assignment converts the value to
//! the variable's type. What an expression reads of the catalog is known for
//! the few catalog views whose rows the analyzer holds (`EXISTS (SELECT FROM
//! pg_roles WHERE rolname = ...)`, `pg_publication`).
//!
//! A statement whose effect depends on what the analyzer can't know — a
//! loop over a table's rows, an `EXECUTE` of a computed string, a condition
//! it can't decide — is not run: what it *may* change is recorded instead,
//! in the catalog's [`Uncertain`] state, from the statements it may run
//! (an `EXECUTE format('GRANT %s ON %s TO %I', ...)` may grant privileges to
//! the role the last argument names; a fully unknown string may change
//! anything). The block then goes on: what follows certainly runs. Only a
//! statement that may leave the block (`RETURN`, an `EXIT` out of an
//! enclosing loop) makes the rest of it uncertain the same way.
//!
//! Errors are certain wherever the analyzer is certain of what ran before:
//! a failing statement, `RAISE EXCEPTION`, an expression that fails, a value
//! the variable's type rejects — they fail the migration as in PG. Once the catalog itself is
//! uncertain, a failing statement only becomes uncertain too. An error
//! inside a block with an EXCEPTION clause rolls the block back; `WHEN
//! OTHERS` then runs its handler, and a duplicate-object error runs a
//! `duplicate_object` handler certainly (whether creating the object
//! fails is the catalog's to decide — the `CREATE ROLE x` idiom, like its
//! `IF NOT EXISTS (SELECT FROM pg_roles …)` form), while another specific
//! condition may or may not match (the analyzer's other errors don't
//! carry the SQLSTATE the condition is matched against): the handlers may
//! run. A block with handlers whose body ran something uncertain may have
//! caught an error from it: the body's
//! effects may have been rolled back, and its handlers may have run.
//!
//! `CALL` runs a procedure's body the same way ([`call`]): a PL/pgSQL body
//! through this simulation, its arguments values the analyzer doesn't know;
//! a `LANGUAGE sql` body statement by statement, through the migration's
//! own interpreter, a query reading the arguments analyzed with them as
//! parameters. Bodies in other languages, or run under `SECURITY DEFINER`
//! or `SET` clauses, are not followed: what they may change is recorded
//! ([`super::calls`]), as for the routines a statement or an expression
//! calls without the analyzer running them, and the triggers it fires.
//!
//! A migration's `SELECT f(...)` (or a body's `PERFORM f(...)`) of a
//! PL/pgSQL function runs its body too ([`select_call`]), its arguments the
//! values the call passes as far as they are known, under its `SET
//! search_path` (the one `SET` clause followed); a call of one inside an
//! expression the analyzer evaluates gives the value its `RETURN` certainly
//! returns, the body run on a copy of the catalog ([`function_value`]).

use std::collections::BTreeMap;

use typedpg_pg_query::ast::{self, KeywordKind, Token};
use typedpg_pg_query::plpgsql::{self, Datum, Stmt};

use super::DdlError;
use super::functions::{AtomicBody, RoutineSource};
use super::symbolic::{self, Type, Typed, Val};
use super::uncertain::Uncertain;
use crate::error::AnalyzeError;
use crate::eval::Failure;
use crate::oid::{PgProcOid, PgTypeOid};
use crate::pg_catalog::oid;
use crate::pg_catalog::{PgCatalog, PgProc, ProKind, TypType};

/// How many iterations of a loop over constants the analyzer runs; a
/// longer loop is uncertain.
const MAX_ITERATIONS: usize = 1000;

/// How many the loops of one top-level statement run together, one inside
/// another included.
const MAX_ALL_ITERATIONS: usize = 5000;

/// A block variable (`PLpgSQL_var`, `_rec`, `_row` datum).
#[derive(Clone)]
struct Variable {
    name: String,
    /// The declared type, as a type name the analyzer resolves (`None` for
    /// records and rows).
    type_name: Option<String>,
    /// The declared type (`None` for records and rows).
    ty: Option<Type>,
    /// The DEFAULT expression (`default_val`).
    default: Option<String>,
    /// The current value (see [`Val`]); NULL to start with.
    value: Val,
    /// For a row (an `INTO` target list), the varnos of its fields'
    /// variables.
    fields: Option<Vec<i32>>,
    /// A record or a row: read by field.
    is_record: bool,
    /// A record's fields' values, by name, when it holds a row the
    /// analyzer follows.
    record: Option<BTreeMap<String, Typed>>,
}

impl Variable {
    /// Its value and type.
    fn typed(&self) -> Typed {
        Typed {
            val: self.value.clone(),
            ty: self.ty.map(|(t, _)| t),
        }
    }

    /// Assign it `value`, converted to its type (exec_assign_value).
    fn assign(&mut self, value: &Typed, interp: &PgCatalog) -> Result<(), Failure> {
        self.record = None;
        self.value = Val::any();
        if let Some(ty) = self.ty {
            self.value = value.assigned_to(ty, interp)?;
        }
        Ok(())
    }

    /// The same where it isn't certain to happen.
    fn set(&mut self, value: &Typed, interp: &PgCatalog) {
        // (After one that fails nothing runs.)
        let _ = self.assign(value, interp);
    }
}

/// How running a statement list ended.
enum Flow {
    /// Ran to its end.
    Done,
    /// `RETURN`: the block is over.
    Return,
    /// `EXIT [label]`.
    Exit(Option<String>),
    /// `CONTINUE [label]`.
    Continue(Option<String>),
    /// Control may have left by a way the analyzer can't tell: nothing after
    /// it runs, and what would have run is recorded as uncertain.
    Unknown,
}

#[derive(Clone)]
struct Run {
    variables: Vec<Variable>,
    /// The block runs in an atomic context: transaction control fails
    /// (`_SPI_commit` / `_SPI_rollback`: "invalid transaction
    /// termination").
    atomic: bool,
    /// A procedure's body: `$n` reads an argument.
    arguments: bool,
    /// Something ran whose outcome the analyzer doesn't know, and may have
    /// raised an error an enclosing block's handler caught.
    may_raise: bool,
    /// Running the body of a block with exception handlers: a statement
    /// that may fail on data the analyzer doesn't hold (a unique
    /// violation, a division by zero) sets [`Self::may_raise`].
    guarded: bool,
    /// The varnos in scope, innermost last: the blocks' declarations and
    /// the loops' targets entered.
    scope: Vec<i32>,
    /// The value a function's `RETURN expr` certainly returned.
    returned: Option<Typed>,
    /// Whether the role the body runs as is certainly a superuser, when
    /// it isn't the session's current one (a body whose effects are only
    /// collected, see [`plpgsql_effects`]).
    superuser: Option<bool>,
}

thread_local! {
    /// What the bodies running may have changed (see [`Uncertain`]),
    /// innermost top-level run last: kept apart from the catalog, which a
    /// subtransaction's rollback restores.
    static PENDING: std::cell::RefCell<Vec<Uncertain>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Collects what a top-level `DO` or `CALL` may change while it runs.
struct Pending;

impl Pending {
    fn enter() -> Pending {
        PENDING.with_borrow_mut(|stack| stack.push(Uncertain::default()));
        Pending
    }

    /// What was recorded while it ran.
    fn finish(self) -> Uncertain {
        let found = PENDING
            .with_borrow_mut(|stack| stack.pop())
            .unwrap_or_default();
        std::mem::forget(self);
        found
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        PENDING.with_borrow_mut(|stack| stack.pop());
    }
}

/// Record that the running body may have changed `found`, now.
pub(crate) fn note(interp: &mut PgCatalog, found: &Uncertain) {
    if found.is_empty() {
        return;
    }
    PENDING.with_borrow_mut(|stack| {
        if let Some(top) = stack.last_mut() {
            top.merge(found);
        }
    });
    record(interp, found);
}

/// Record `found` in the catalog.
pub(super) fn record(interp: &mut PgCatalog, found: &Uncertain) {
    if found.is_empty() {
        return;
    }
    interp.roles.uncertain.merge(found);
    if found.routines {
        interp.forget_user_routine_bodies();
    }
}

/// After a rollback inside the running body: what it recorded still holds.
fn restore_pending(interp: &mut PgCatalog) {
    let found = PENDING.with_borrow(|stack| stack.last().cloned().unwrap_or_default());
    record(interp, &found);
}

/// Run `f`, the statements of `sql`, which the body certainly runs: an
/// error is certain — unless a change the analyzer couldn't follow may
/// already have been recorded (see
/// [`super::uncertain::Uncertain::unfollowable`]), when the statements'
/// effect only becomes uncertain (`None`) and the migration statement
/// fails at its end either way.
fn certainly<R>(
    interp: &mut PgCatalog,
    sql: &str,
    f: impl FnOnce(&mut PgCatalog) -> Result<R, DdlError>,
) -> Result<Option<R>, DdlError> {
    // A relation it names without a schema may be a temporary table code
    // earlier in the transaction created out of sight: what it does is
    // structural uncertainty (an error of the migration's statement).
    if !interp.roles.uncertain.temporary_tables.is_empty()
        && typedpg_pg_query::parse(sql).map_or(true, |parsed| {
            parsed
                .tree
                .stmts
                .iter()
                .filter_map(|raw| raw.stmt.as_ref())
                .any(|stmt| super::calls::may_name_temporary_table(interp, stmt))
        })
    {
        note(
            interp,
            &Uncertain {
                catalog: true,
                ..Uncertain::default()
            },
        );
        return Ok(None);
    }
    let may_fail_on = interp.roles.uncertain.unfollowable().is_some();
    uncertain_unless(interp, may_fail_on, f)
}

/// [`certainly`], once whether an error may come from what is uncertain
/// (`may_fail_on`) is known.
fn uncertain_unless<R>(
    interp: &mut PgCatalog,
    may_fail_on: bool,
    f: impl FnOnce(&mut PgCatalog) -> Result<R, DdlError>,
) -> Result<Option<R>, DdlError> {
    if !may_fail_on {
        return f(interp).map(Some);
    }
    let start = interp.snapshot();
    match f(interp) {
        Ok(r) => Ok(Some(r)),
        Err(_) => {
            interp.roll_back_to(&start);
            restore_pending(interp);
            Ok(None)
        }
    }
}

/// Run the `DO` statement `stmt` of a migration: ExecuteDoStmt runs the
/// block non-atomically only as a top-level statement outside a
/// transaction block (standard_ProcessUtility's isAtomicContext; the
/// implicit block of a multi-statement query counts). What the block may
/// have changed stays recorded in the catalog.
pub(crate) fn execute(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::DoStmt,
) -> Result<(), DdlError> {
    let atomic = interp.in_transaction_block;
    let pending = Pending::enter();
    run_do_block(interp, stmt, atomic)?;
    let found = pending.finish();
    record(interp, &found);
    Ok(())
}

/// A `DO` statement a running body executes — a PL/pgSQL `DO`
/// (exec_stmt_call with `is_call` false), an `EXECUTE`d one, a SQL
/// procedure's — as standard_ProcessUtility runs it: compiled
/// (function_body::do_block), then run, atomically when `atomic`.
fn run_nested_do(interp: &mut PgCatalog, stmt: &ast::Node, atomic: bool) -> Result<Flow, DdlError> {
    let ast::Node::DoStmt(do_stmt) = stmt else {
        return Ok(Flow::Unknown);
    };
    super::fk_bypass::note(interp, stmt);
    super::function_body::do_block(interp, do_stmt)?;
    super::note_user_code(interp);
    run_do_block(interp, do_stmt, atomic)
}

/// Nothing of a body is known: it may have changed anything.
fn unknowable(interp: &mut PgCatalog) -> Result<Flow, DdlError> {
    note(
        interp,
        &Uncertain {
            catalog: true,
            ..Uncertain::default()
        },
    );
    Ok(Flow::Unknown)
}

/// Run the PL/pgSQL block of `DO` statement `stmt`
/// (plpgsql_inline_handler), atomically when `atomic`, unless that would
/// nest too deep (see [`enter_body`]). A block in another language, or
/// one that doesn't compile, may change anything.
fn run_do_block(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::DoStmt,
    atomic: bool,
) -> Result<Flow, DdlError> {
    // The block's statements are parsed from its code, not the migration.
    let _barrier = crate::error::DiagContextGuard::barrier();
    let mut code = None;
    let mut language = "plpgsql".to_owned();
    for arg in &stmt.args {
        let Some(ast::Node::DefElem(de)) = arg.as_ref() else {
            continue;
        };
        let Some(ast::Node::String(s)) = de.arg.as_ref() else {
            continue;
        };
        match de.defname.as_str() {
            "as" => code = Some(s.sval.clone()),
            "language" => language = s.sval.to_ascii_lowercase(),
            _ => {}
        }
    }
    let (Some(code), "plpgsql") = (code, language.as_str()) else {
        return unknowable(interp);
    };
    // The block as the body of a function, as function_body::do_block
    // compiles it.
    let mut tag = String::from("do");
    while code.contains(&format!("${tag}$")) {
        tag.push('x');
    }
    let sql = format!(
        "CREATE FUNCTION inline_code_block() RETURNS void LANGUAGE plpgsql AS ${tag}${code}${tag}$"
    );
    let Ok(parsed) = typedpg_pg_query::parse_plpgsql_with_catalog(&sql, &*interp) else {
        return unknowable(interp);
    };
    let Some(function) = parsed.first() else {
        return unknowable(interp);
    };
    let Some(action) = &function.action else {
        return unknowable(interp);
    };
    let Some(_leave) = enter_body(None) else {
        return unknowable(interp);
    };
    let mut run = Run {
        variables: variables(function),
        atomic,
        arguments: false,
        may_raise: false,
        guarded: false,
        scope: Vec::new(),
        returned: None,
        superuser: None,
    };
    // The block's RETURN ends the block, not its caller.
    Ok(match run.block(interp, action)? {
        Flow::Unknown => Flow::Unknown,
        _ if run.may_raise => Flow::Unknown,
        _ => Flow::Done,
    })
}

/// Whether value `value` is certainly known — an expression the analyzer
/// computed it from could not have failed.
fn is_certain(value: &Val) -> bool {
    match value {
        Val::Array(elements) => elements.iter().all(is_certain),
        other => other.as_known().is_some(),
    }
}

/// The function's datums, by varno.
fn variables(function: &plpgsql::Function) -> Vec<Variable> {
    function
        .datums
        .iter()
        .map(|datum| {
            let (datatype, default, fields, is_record) = match datum {
                Datum::Var(v) | Datum::Promise(v) => {
                    (v.datatype.as_ref(), v.default_val.as_ref(), None, false)
                }
                Datum::Row(r) => (
                    None,
                    r.default_val.as_ref(),
                    // A dropped column's field has no variable.
                    Some(
                        r.fields
                            .iter()
                            .filter(|f| f.name.is_some())
                            .map(|f| f.varno)
                            .collect(),
                    ),
                    true,
                ),
                Datum::Rec(r) => (None, r.default_val.as_ref(), None, true),
                Datum::Recfield(_) => (None, None, None, false),
            };
            Variable {
                name: datum.refname().unwrap_or_default().to_owned(),
                type_name: datatype.map(type_name),
                ty: datatype.and_then(|t| {
                    let typmod = (t.atttypmod >= 0).then_some(t.atttypmod);
                    Some((PgTypeOid::new(t.typoid)?, typmod))
                }),
                default: default.map(|e| e.query.clone()),
                // A variable starts out NULL; its DEFAULT is evaluated at
                // block entry.
                value: Val::known(None),
                fields,
                is_record,
                record: None,
            }
        })
        .collect()
}

/// A declared type as a type name: its name as written (`origtypname`),
/// each part quoted, or the resolved name.
fn type_name(datatype: &plpgsql::Type) -> String {
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let written: Vec<String> = datatype
        .origtypname
        .iter()
        .flat_map(|t| &t.names)
        .filter_map(|n| match n {
            Some(ast::Node::String(s)) => Some(quote(&s.sval)),
            _ => None,
        })
        .collect();
    if written.is_empty() {
        quote(&datatype.typname)
    } else {
        written.join(".")
    }
}

/// The SQL text of a `PLpgSQL_expr`.
fn expr_query(expr: Option<&plpgsql::Expr>) -> Option<&str> {
    expr.map(|e| e.query.as_str())
}

/// The SQL texts of the expressions and queries statement `stmt` evaluates
/// itself (not those of the statements nested in it).
fn own_expressions(stmt: &Stmt) -> Vec<&str> {
    let mut exprs: Vec<Option<&plpgsql::Expr>> = Vec::new();
    match stmt {
        Stmt::Assign(s) => exprs.push(s.expr.as_ref()),
        Stmt::If(s) => {
            exprs.push(s.cond.as_ref());
            exprs.extend(s.elsif_list.iter().map(|e| e.cond.as_ref()));
        }
        Stmt::Case(s) => {
            exprs.push(s.t_expr.as_ref());
            exprs.extend(s.case_when_list.iter().map(|w| w.expr.as_ref()));
        }
        Stmt::While(s) => exprs.push(s.cond.as_ref()),
        Stmt::Fori(s) => exprs.extend([s.lower.as_ref(), s.upper.as_ref(), s.step.as_ref()]),
        Stmt::Fors(s) => exprs.push(s.query.as_ref()),
        Stmt::Forc(s) => exprs.push(s.argquery.as_ref()),
        Stmt::ForeachA(s) => exprs.push(s.expr.as_ref()),
        Stmt::Exit(s) => exprs.push(s.cond.as_ref()),
        Stmt::Return(s) => exprs.push(s.expr.as_ref()),
        Stmt::ReturnNext(s) => exprs.push(s.expr.as_ref()),
        Stmt::ReturnQuery(s) => {
            exprs.extend([s.query.as_ref(), s.dynquery.as_ref()]);
            exprs.extend(s.params.iter().map(Some));
        }
        Stmt::Raise(s) => {
            exprs.extend(s.params.iter().map(Some));
            exprs.extend(s.options.iter().map(|o| o.expr.as_ref()));
        }
        Stmt::Assert(s) => exprs.extend([s.cond.as_ref(), s.message.as_ref()]),
        Stmt::Execsql(s) => exprs.push(s.sqlstmt.as_ref()),
        Stmt::Dynexecute(s) => {
            exprs.push(s.query.as_ref());
            exprs.extend(s.params.iter().map(Some));
        }
        Stmt::Dynfors(s) => {
            exprs.push(s.query.as_ref());
            exprs.extend(s.params.iter().map(Some));
        }
        Stmt::Open(s) => {
            exprs.extend([s.argquery.as_ref(), s.query.as_ref(), s.dynquery.as_ref()]);
            exprs.extend(s.params.iter().map(Some));
        }
        Stmt::Fetch(s) => exprs.push(s.expr.as_ref()),
        Stmt::Perform(s) => exprs.push(s.expr.as_ref()),
        Stmt::Call(s) => exprs.push(s.expr.as_ref()),
        Stmt::Block(_)
        | Stmt::Loop(_)
        | Stmt::Getdiag(_)
        | Stmt::Close(_)
        | Stmt::Commit(_)
        | Stmt::Rollback(_) => {}
    }
    exprs.into_iter().filter_map(expr_query).collect()
}

/// The right-hand side of assignment `query` (`name := expr` or `name =
/// expr`) onto the whole variable `name`.
fn assignment_rhs<'q>(query: &'q str, name: &str) -> Option<&'q str> {
    let rest = query.trim_start();
    let rest = rest
        .get(..name.len())
        .filter(|head| head.eq_ignore_ascii_case(name))
        .map(|_| rest[name.len()..].trim_start())?;
    rest.strip_prefix(":=").or_else(|| rest.strip_prefix('='))
}

/// Whether running `stmt` may leave the statement list it is in: a
/// `RETURN`, or an `EXIT` / `CONTINUE` aimed at a loop or block around it.
fn escapes(stmt: &Stmt) -> bool {
    fn walk(stmt: &Stmt, labels: &mut Vec<String>, in_loop: bool) -> bool {
        let list = |list: &[Stmt], labels: &mut Vec<String>, in_loop: bool| {
            list.iter().any(|s| walk(s, labels, in_loop))
        };
        let looped = |label: &Option<String>, body: &[Stmt], labels: &mut Vec<String>| {
            labels.extend(label.clone());
            let out = list(body, labels, true);
            if label.is_some() {
                labels.pop();
            }
            out
        };
        match stmt {
            Stmt::Return(_) => true,
            Stmt::Exit(e) => match &e.label {
                None => !in_loop,
                Some(label) => !labels.contains(label),
            },
            Stmt::Block(b) => {
                labels.extend(b.label.clone());
                let out = list(&b.body, labels, in_loop)
                    || b.exceptions
                        .iter()
                        .flat_map(|e| &e.exc_list)
                        .any(|h| list(&h.action, labels, in_loop));
                if b.label.is_some() {
                    labels.pop();
                }
                out
            }
            Stmt::If(s) => {
                list(&s.then_body, labels, in_loop)
                    || s.elsif_list.iter().any(|e| list(&e.stmts, labels, in_loop))
                    || list(&s.else_body, labels, in_loop)
            }
            Stmt::Case(s) => {
                s.case_when_list
                    .iter()
                    .any(|w| list(&w.stmts, labels, in_loop))
                    || list(&s.else_stmts, labels, in_loop)
            }
            Stmt::Loop(s) => looped(&s.label, &s.body, labels),
            Stmt::While(s) => looped(&s.label, &s.body, labels),
            Stmt::Fori(s) => looped(&s.label, &s.body, labels),
            Stmt::Fors(s) => looped(&s.label, &s.body, labels),
            Stmt::Forc(s) => looped(&s.label, &s.body, labels),
            Stmt::ForeachA(s) => looped(&s.label, &s.body, labels),
            Stmt::Dynfors(s) => looped(&s.label, &s.body, labels),
            _ => false,
        }
    }
    walk(stmt, &mut Vec::new(), false)
}

impl Run {
    /// The variable `name` reads: the innermost one in scope (a block's
    /// declarations, a loop's target), or the only variable of that name.
    /// `Err(())` when several are and none is in scope: which one is meant
    /// isn't followed.
    fn lookup(&self, name: &str, record: bool) -> Option<Result<&Variable, ()>> {
        let matches = |v: &Variable| v.name == name && (!record || v.is_record);
        if let Some(v) = self
            .scope
            .iter()
            .rev()
            .filter_map(|&varno| self.variables.get(usize::try_from(varno).ok()?))
            .find(|v| matches(v))
        {
            return Some(Ok(v));
        }
        let mut found = self.variables.iter().filter(|v| matches(v));
        let first = found.next()?;
        Some(if found.next().is_some() {
            Err(())
        } else {
            Ok(first)
        })
    }
}

/// The block's variables, as an expression reads them.
struct Reads<'a> {
    run: &'a Run,
    interp: &'a PgCatalog,
    /// The statement certainly runs: what it asks the catalog, it answers as
    /// it is now (`current_setting('search_path')`, `EXISTS (SELECT FROM
    /// pg_roles ...)`).
    now: bool,
}

impl symbolic::Scope for Reads<'_> {
    fn variable(&self, name: &str) -> Option<Typed> {
        Some(match self.run.lookup(name, false)? {
            Ok(v) if !v.is_record => v.typed(),
            _ => Typed::any(),
        })
    }

    fn field(&self, record: &str, field: &str) -> Option<Typed> {
        Some(match self.run.lookup(record, true)? {
            Ok(v) => v
                .record
                .as_ref()
                .and_then(|fields| fields.get(field).cloned())
                .unwrap_or_else(Typed::any),
            Err(()) => Typed::any(),
        })
    }

    fn interp(&self) -> &PgCatalog {
        self.interp
    }

    fn catalog(&self) -> Option<&PgCatalog> {
        self.now.then_some(self.interp)
    }
}

/// `result` of what certainly runs: its error is the body's, unless a change
/// the analyzer couldn't follow may have altered what it comes from.
fn or_fails<T>(interp: &PgCatalog, result: Result<T, Failure>, unknown: T) -> Result<T, DdlError> {
    match result {
        Ok(value) => Ok(value),
        Err(_) if interp.roles.uncertain.unfollowable().is_some() => Ok(unknown),
        Err(e) => Err(DdlError::Parse(e.at(None).to_string())),
    }
}

/// One iteration's values for a loop's target.
#[derive(Clone)]
enum Binding {
    /// A scalar variable's value.
    Value(Typed),
    /// A record's (or row's) fields, by name, in order.
    Fields(Vec<(String, Typed)>),
}

/// A binding standing for any of `bindings`: each value, or each field,
/// joined (a field some lack is unknown).
fn join_bindings(bindings: impl IntoIterator<Item = Binding>) -> Binding {
    let mut joined: Option<Binding> = None;
    for binding in bindings {
        joined = Some(match (joined, binding) {
            (None, b) => b,
            (Some(Binding::Value(a)), Binding::Value(b)) => Binding::Value(a.join(&b)),
            (Some(Binding::Fields(a)), Binding::Fields(b)) => Binding::Fields(
                a.into_iter()
                    .map(|(name, value)| {
                        let joined = match b.iter().find(|(n, _)| *n == name) {
                            Some((_, other)) => value.join(other),
                            None => Typed::any(),
                        };
                        (name, joined)
                    })
                    .collect(),
            ),
            _ => Binding::Value(Typed::any()),
        });
    }
    // A loop over nothing runs no iteration: its target's value doesn't
    // matter.
    joined.unwrap_or(Binding::Value(Typed::null()))
}

impl Run {
    /// Its variables, as a statement that certainly runs now reads them.
    fn now<'a>(&'a self, interp: &'a PgCatalog) -> Reads<'a> {
        Reads {
            run: self,
            interp,
            now: true,
        }
    }

    /// As one that may run later does.
    fn later<'a>(&'a self, interp: &'a PgCatalog) -> Reads<'a> {
        Reads {
            run: self,
            interp,
            now: false,
        }
    }

    /// The value of `query`, which certainly runs now.
    fn value(&self, interp: &PgCatalog, query: &str) -> Result<Typed, DdlError> {
        let value = symbolic::eval(&self.now(interp), query);
        or_fails(interp, value, Typed::any())
    }

    /// The value of `query`, were it to run later.
    fn possible(&self, interp: &PgCatalog, query: &str) -> Typed {
        symbolic::eval(&self.later(interp), query).unwrap_or_else(|_| Typed::any())
    }

    /// Whether the condition `query`, which certainly runs now, holds.
    fn holds(&self, interp: &PgCatalog, query: Option<&str>) -> Result<Option<bool>, DdlError> {
        let Some(query) = query else {
            return Ok(None);
        };
        or_fails(interp, symbolic::truth(&self.now(interp), query), None)
    }

    /// Whether SQL `query` reads one of the block's variables (any
    /// identifier naming one — a column of the same name counts too, which
    /// only makes the run stop earlier).
    fn reads_variables(&self, query: &str) -> bool {
        let Ok(scan) = typedpg_pg_query::scan(query) else {
            return true;
        };
        scan.tokens.iter().any(|t| {
            // `$n`: an argument, by position.
            if t.token == Token::Param && self.arguments {
                return true;
            }
            let identifier = t.token == Token::Ident
                || matches!(
                    t.keyword_kind,
                    KeywordKind::UnreservedKeyword
                        | KeywordKind::ColNameKeyword
                        | KeywordKind::TypeFuncNameKeyword
                );
            if !identifier {
                return false;
            }
            let (Ok(start), Ok(end)) = (usize::try_from(t.start), usize::try_from(t.end)) else {
                return true;
            };
            let Some(text) = query.get(start..end) else {
                return true;
            };
            let name = match text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
                Some(quoted) => quoted.replace("\"\"", "\""),
                None => text.to_ascii_lowercase(),
            };
            self.variables.iter().any(|v| v.name == name)
        })
    }

    /// `query`, a `SELECT` of expressions only (no `FROM`), with every
    /// variable it reads replaced by its value — as PL/pgSQL passes it, a
    /// value of the variable's type — when the analyzer knows them all.
    /// In such a query every name that isn't a function's, a type's or an
    /// alias is a variable or an error.
    fn substitute(&self, interp: &PgCatalog, query: &str) -> Option<String> {
        let parsed = typedpg_pg_query::parse(query).ok()?;
        let [raw] = parsed.tree.stmts.as_slice() else {
            return None;
        };
        let Some(ast::Node::SelectStmt(select)) = raw.stmt.as_ref() else {
            return None;
        };
        if !select.from_clause.is_empty()
            || select.with_clause.is_some()
            || select.larg.is_some()
            || select.into_clause.is_some()
            || !select.values_lists.is_empty()
        {
            return None;
        }
        let scan = typedpg_pg_query::scan(query).ok()?;
        let live = self.now(interp);
        let mut out = String::new();
        let mut copied = 0;
        let tokens = &scan.tokens;
        for (i, t) in tokens.iter().enumerate() {
            if t.token == Token::Param {
                return None;
            }
            let identifier = t.token == Token::Ident
                || matches!(
                    t.keyword_kind,
                    KeywordKind::UnreservedKeyword
                        | KeywordKind::ColNameKeyword
                        | KeywordKind::TypeFuncNameKeyword
                );
            if !identifier {
                continue;
            }
            let start = usize::try_from(t.start).ok()?;
            let end = usize::try_from(t.end).ok()?;
            let text = query.get(start..end)?;
            let name = match text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
                Some(quoted) => quoted.replace("\"\"", "\""),
                None => text.to_ascii_lowercase(),
            };
            let Some(variable) = self.variables.iter().find(|v| v.name == name) else {
                continue;
            };
            let text_of = |token: Option<&ast::ScanToken>| {
                token
                    .and_then(|t| {
                        query.get(usize::try_from(t.start).ok()?..usize::try_from(t.end).ok()?)
                    })
                    .unwrap_or_default()
            };
            let before = text_of(i.checked_sub(1).and_then(|j| tokens.get(j)));
            let after = text_of(tokens.get(i + 1));
            // A function's name, a type's, an alias, a qualified name.
            if after == "(" || after == "." || before == "." || before == "::" {
                continue;
            }
            if before.eq_ignore_ascii_case("as") {
                continue;
            }
            if variable.is_record {
                return None;
            }
            let value = symbolic::Scope::variable(&live, &name)?.val;
            let value = value.as_known()?;
            let literal = match value {
                Some(text) => format!("'{}'", text.replace('\'', "''")),
                None => "NULL".to_owned(),
            };
            out.push_str(query.get(copied..start)?);
            // A string type's value as a plain literal, which resolves to
            // the parameter's string type as the variable would (and which
            // `set_config` reads as the constant it is).
            let string_type = variable.ty.is_some_and(|(t, typmod)| {
                typmod.is_none() && [oid::TEXT, oid::VARCHAR, oid::NAME].contains(&t)
            });
            match &variable.type_name {
                Some(type_name) if !string_type || value.is_none() => {
                    out.push_str(&format!("CAST({literal} AS {type_name})"));
                }
                _ => out.push_str(&literal),
            }
            copied = end;
        }
        out.push_str(query.get(copied..)?);
        Some(out)
    }

    fn variable_mut(&mut self, varno: i32) -> Option<&mut Variable> {
        usize::try_from(varno)
            .ok()
            .and_then(|i| self.variables.get_mut(i))
    }

    /// Bind a loop's target `varno` for one iteration.
    fn bind(&mut self, interp: &PgCatalog, varno: i32, binding: &Binding) {
        let row_fields = self.variable_mut(varno).and_then(|v| v.fields.clone());
        match (binding, row_fields) {
            (Binding::Value(value), _) => {
                if let Some(v) = self.variable_mut(varno) {
                    v.set(value, interp);
                }
            }
            // A row: its variables, by position.
            (Binding::Fields(fields), Some(varnos)) => {
                for (i, &field) in varnos.iter().enumerate() {
                    let value = fields
                        .get(i)
                        .map_or_else(Typed::any, |(_, value)| value.clone());
                    if let Some(v) = self.variable_mut(field) {
                        v.set(&value, interp);
                    }
                }
            }
            (Binding::Fields(fields), None) => {
                if let Some(v) = self.variable_mut(varno) {
                    v.value = Val::any();
                    v.record = Some(fields.iter().cloned().collect());
                }
            }
        }
    }

    /// A loop's body may run any number of times, its target bound to
    /// `target` (whatever row it reads) at each iteration: what it may
    /// change goes to `found`. Each pass starts from what the loop started
    /// with merged with what the previous pass left, until the values
    /// settle; a value still changing after a few passes is unknown. After
    /// the loop, the variables hold what they held before it or what the
    /// body left.
    fn taint_loop(
        &mut self,
        interp: &PgCatalog,
        body: &[Stmt],
        target: Option<(i32, Binding)>,
        found: &mut Uncertain,
    ) {
        const PASSES: usize = 3;
        let before = self.clone();
        let mut start = before.clone();
        for pass in 0..=PASSES {
            let mut walk = start.clone();
            if let Some((varno, binding)) = &target {
                walk.scope.push(*varno);
                walk.bind(interp, *varno, binding);
            }
            for stmt in body {
                walk.taint(interp, stmt, found);
            }
            walk.scope.truncate(before.scope.len());
            let mut next = before.clone();
            next.join_from(&walk);
            let settled = next.same_values(&start);
            start = next;
            if settled {
                break;
            }
            if pass + 1 == PASSES {
                // Still changing: what changes is unknown.
                for (v, b) in start.variables.iter_mut().zip(&before.variables) {
                    if v.value != b.value {
                        v.value = Val::any();
                    }
                    if v.record != b.record {
                        v.record = None;
                    }
                }
            }
        }
        *self = start;
    }

    /// Whether every variable holds the same values as in `other`.
    fn same_values(&self, other: &Run) -> bool {
        self.variables
            .iter()
            .zip(&other.variables)
            .all(|(a, b)| a.value == b.value && a.record == b.record)
    }

    /// Every variable may hold what it holds in `other` too.
    fn join_from(&mut self, other: &Run) {
        for (mine, theirs) in self.variables.iter_mut().zip(&other.variables) {
            mine.value = mine.value.join(&theirs.value);
            mine.record = match (mine.record.take(), &theirs.record) {
                (Some(a), Some(b)) => Some(
                    a.into_iter()
                        .map(|(name, value)| {
                            let joined = match b.get(&name) {
                                Some(other) => value.join(other),
                                None => Typed::any(),
                            };
                            (name, joined)
                        })
                        .collect(),
                ),
                _ => None,
            };
        }
    }

    /// Run one statement. In the body of a block with exception handlers,
    /// one that may fail on the rows it reads or writes — any SQL or
    /// `EXECUTE`d statement but the `CREATE ROLE` whose duplicate
    /// [`Self::guarded_block`] decides, a `PERFORM`, a `CALL`, a `RAISE`
    /// of a value the analyzer doesn't know — may have raised the error a
    /// handler catches.
    fn statement(&mut self, interp: &mut PgCatalog, stmt: &Stmt) -> Result<Flow, DdlError> {
        let flow = self.follow(interp, stmt)?;
        if self.guarded {
            let may_fail = match stmt {
                Stmt::Execsql(s) => !expr_query(s.sqlstmt.as_ref()).is_some_and(|query| {
                    typedpg_pg_query::parse(query).is_ok_and(|parsed| {
                        matches!(
                            parsed.tree.stmts.as_slice(),
                            [raw] if matches!(raw.stmt, Some(ast::Node::CreateRoleStmt(_)))
                        )
                    })
                }),
                Stmt::Dynexecute(_) | Stmt::Perform(_) | Stmt::Call(_) => true,
                Stmt::Raise(s) => s
                    .params
                    .iter()
                    .map(|p| p.query.as_str())
                    .chain(s.options.iter().filter_map(|o| expr_query(o.expr.as_ref())))
                    .any(|q| {
                        !symbolic::eval(&self.now(interp), q).is_ok_and(|v| is_certain(&v.val))
                    }),
                _ => false,
            };
            if may_fail {
                self.may_raise = true;
            }
        }
        Ok(flow)
    }

    /// [`Self::statement`], run.
    fn follow(&mut self, interp: &mut PgCatalog, stmt: &Stmt) -> Result<Flow, DdlError> {
        // The routines its own expressions call run (a SQL statement's
        // are recorded as it is applied, a CALL's as it runs).
        if !matches!(
            stmt,
            Stmt::Block(_) | Stmt::Execsql(_) | Stmt::Perform(_) | Stmt::Call(_)
        ) {
            let mut found = Uncertain::default();
            self.expression_calls(interp, stmt, &mut found);
            note(interp, &found);
        }
        match stmt {
            Stmt::Block(block) => self.block(interp, block),
            Stmt::Execsql(s) => {
                let Some(query) = expr_query(s.sqlstmt.as_ref()) else {
                    return self.unknown(interp, stmt);
                };
                if let Ok(parsed) = typedpg_pg_query::parse(query) {
                    for raw in &parsed.tree.stmts {
                        refuse_copy_to_or_from_client(raw.stmt.as_ref())?;
                    }
                }
                if !runs_in_a_function(interp, query) {
                    return self.unknown(interp, stmt);
                }
                let query = match self.reads_variables(query) {
                    false => query.to_owned(),
                    true => match self.substitute(interp, query) {
                        Some(query) => query,
                        None => return self.unknown(interp, stmt),
                    },
                };
                let ran = certainly(interp, &query, |interp| super::apply_sql_to(interp, &query))?;
                if ran.is_none() {
                    return self.unknown(interp, stmt);
                }
                if s.into {
                    // The targets get the row's values; STRICT fails
                    // unless exactly one row comes back.
                    self.forget_targets(s.target);
                    if s.strict {
                        self.may_raise = true;
                    }
                }
                Ok(Flow::Done)
            }
            Stmt::Dynexecute(s) => {
                if s.into || !s.params.is_empty() {
                    return self.unknown(interp, stmt);
                }
                let value = match expr_query(s.query.as_ref()) {
                    Some(query) => self.value(interp, query)?,
                    None => return self.unknown(interp, stmt),
                };
                let sql = match value.printed(interp) {
                    Some(Some(sql)) => sql,
                    // exec_stmt_dynexecute.
                    Some(None) => {
                        return Err(DdlError::NullValueNotAllowed(
                            "query string argument of EXECUTE is null".into(),
                        ));
                    }
                    // A string that may be NULL fails on that one.
                    None => return self.unknown(interp, stmt),
                };
                if !runs_in_a_function(interp, &sql) {
                    return self.unknown(interp, stmt);
                }
                // exec_stmt_dynexecute runs it atomically (SPI_execute_extended
                // without allow_nonatomic).
                match certainly(interp, &sql, |interp| run_sql(interp, &sql, true))? {
                    None => self.unknown(interp, stmt),
                    Some(flow) => Ok(self.ran_body(flow)),
                }
            }
            Stmt::Perform(s) => {
                let Some(query) = expr_query(s.expr.as_ref()) else {
                    return self.unknown(interp, stmt);
                };
                let query = match self.reads_variables(query) {
                    false => query.to_owned(),
                    true => match self.substitute(interp, query) {
                        Some(query) => query,
                        None => return self.unknown(interp, stmt),
                    },
                };
                let ran = certainly(interp, &query, |interp| super::apply_sql_to(interp, &query))?;
                if ran.is_none() {
                    return self.unknown(interp, stmt);
                }
                Ok(Flow::Done)
            }
            Stmt::Assign(s) => self.assign(interp, stmt, s),
            Stmt::Raise(s) => self.raise(interp, s),
            Stmt::Return(s) => {
                if let Some(query) = expr_query(s.expr.as_ref()) {
                    self.returned = Some(self.value(interp, query)?);
                }
                Ok(Flow::Return)
            }
            Stmt::If(s) => self.if_statement(interp, stmt, s),
            Stmt::Exit(s) => {
                let flow = if s.is_exit {
                    Flow::Exit(s.label.clone())
                } else {
                    Flow::Continue(s.label.clone())
                };
                match expr_query(s.cond.as_ref()) {
                    None => Ok(flow),
                    cond => Ok(match self.holds(interp, cond)? {
                        Some(true) => flow,
                        Some(false) => Flow::Done,
                        None => Flow::Unknown,
                    }),
                }
            }
            Stmt::ForeachA(s) => {
                let elements = expr_query(s.expr.as_ref())
                    .and_then(|q| symbolic::array_elements(&self.now(interp), q, s.slice));
                match elements {
                    Some(elements) if may_iterate(elements.len()) => {
                        let bindings = elements.into_iter().map(Binding::Value).collect();
                        self.unroll(interp, s.label.as_ref(), s.varno, &s.body, bindings)
                    }
                    _ => self.unknown(interp, stmt),
                }
            }
            Stmt::Fors(s) => {
                let rows = expr_query(s.query.as_ref())
                    .and_then(|q| symbolic::constant_values_rows(&self.now(interp), q));
                match (rows, s.var) {
                    (Some(rows), Some(var)) if may_iterate(rows.len()) => {
                        let bindings = rows.into_iter().map(Binding::Fields).collect();
                        self.unroll(interp, s.label.as_ref(), var, &s.body, bindings)
                    }
                    _ => self.unknown(interp, stmt),
                }
            }
            Stmt::Fori(s) => match (self.fori_values(interp, s)?, s.var) {
                (Some(values), Some(var)) if may_iterate(values.len()) => {
                    let bindings = values
                        .into_iter()
                        .map(|i| {
                            Binding::Value(Typed::of(oid::INT4, Val::known(Some(i.to_string()))))
                        })
                        .collect();
                    self.unroll(interp, s.label.as_ref(), var, &s.body, bindings)
                }
                _ => self.unknown(interp, stmt),
            },
            Stmt::While(s) => self.repeat(interp, stmt, s.label.as_ref(), s.cond.as_ref(), &s.body),
            Stmt::Loop(s) => self.repeat(interp, stmt, s.label.as_ref(), None, &s.body),
            Stmt::Case(s) => self.case_statement(interp, stmt, s),
            Stmt::Call(s) => self.call(interp, stmt, s),
            // _SPI_commit / _SPI_rollback: an atomic context can't end its
            // transaction.
            Stmt::Commit(_) | Stmt::Rollback(_) if self.atomic => Err(DdlError::UnsupportedDdl(
                "invalid transaction termination".into(),
            )),
            _ => self.unknown(interp, stmt),
        }
    }

    /// A procedure or `DO` block the body ran: an uncertain one recorded
    /// what it may have changed, its own continuation included — the body
    /// goes on, with its outcome uncertain.
    fn ran_body(&mut self, flow: Flow) -> Flow {
        if let Flow::Unknown = flow {
            self.may_raise = true;
        }
        Flow::Done
    }

    /// Statement `stmt` can't be run: record what it may change, and the
    /// values it may leave in the variables. What follows runs, unless
    /// `stmt` may leave the statement list.
    fn unknown(&mut self, interp: &mut PgCatalog, stmt: &Stmt) -> Result<Flow, DdlError> {
        let mut found = Uncertain::default();
        let mut walk = self.clone();
        walk.taint(interp, stmt, &mut found);
        note(interp, &found);
        self.variables = walk.variables;
        self.may_raise = true;
        Ok(if escapes(stmt) {
            Flow::Unknown
        } else {
            Flow::Done
        })
    }

    /// The statements of `rest` may run (control may have left before):
    /// record what they may change.
    fn uncertain_rest(&mut self, interp: &mut PgCatalog, rest: &[Stmt]) {
        let mut found = Uncertain::default();
        let mut walk = self.clone();
        for stmt in rest {
            walk.taint(interp, stmt, &mut found);
        }
        note(interp, &found);
        self.may_raise = true;
    }

    /// The `FOR i IN lower .. upper [BY step]` values, when its bounds are
    /// known. exec_stmt_fori evaluates the lower bound, the upper one, then
    /// the step, each converted to `integer` and checked as it comes: a NULL
    /// one, or a step that isn't positive, fails.
    fn fori_values(
        &self,
        interp: &PgCatalog,
        s: &plpgsql::StmtFori,
    ) -> Result<Option<Vec<i32>>, DdlError> {
        let int = |expr: Option<&plpgsql::Expr>, what: &str| -> Result<Option<i32>, DdlError> {
            let Some(query) = expr_query(expr) else {
                return Ok(None);
            };
            let value = self
                .value(interp, query)?
                .assigned_to((oid::INT4, None), interp);
            match or_fails(interp, value, Val::any())?.as_known() {
                Some(None) => Err(DdlError::UnsupportedDdl(format!(
                    "{what} of FOR loop cannot be null"
                ))),
                Some(Some(value)) => Ok(value.parse().ok()),
                None => Ok(None),
            }
        };
        let Some(lower) = int(s.lower.as_ref(), "lower bound")? else {
            return Ok(None);
        };
        let Some(upper) = int(s.upper.as_ref(), "upper bound")? else {
            return Ok(None);
        };
        let step = match s.step.as_ref() {
            Some(expr) => match int(Some(expr), "BY value")? {
                Some(step) if step <= 0 => {
                    return Err(DdlError::UnsupportedDdl(
                        "BY value of FOR loop must be greater than zero".into(),
                    ));
                }
                Some(step) => step,
                None => return Ok(None),
            },
            None => 1,
        };
        // (It stops at what would overflow.)
        let mut values = Vec::new();
        let mut next = Some(lower);
        while let Some(i) = next.filter(|i| if s.reverse { *i >= upper } else { *i <= upper }) {
            if values.len() >= MAX_ITERATIONS {
                return Ok(None);
            }
            values.push(i);
            next = if s.reverse {
                i.checked_sub(step)
            } else {
                i.checked_add(step)
            };
        }
        Ok(Some(values))
    }

    /// `WHILE condition LOOP`, or a plain `LOOP`, for as long as whether it
    /// goes on is known.
    fn repeat(
        &mut self,
        interp: &mut PgCatalog,
        stmt: &Stmt,
        label: Option<&String>,
        condition: Option<&plpgsql::Expr>,
        body: &[Stmt],
    ) -> Result<Flow, DdlError> {
        let ours = |l: &Option<String>| l.is_none() || l.as_ref() == label;
        for _ in 0..MAX_ITERATIONS {
            if !may_iterate(1) {
                break;
            }
            if condition.is_some() {
                match self.holds(interp, expr_query(condition))? {
                    Some(true) => {}
                    Some(false) => return Ok(Flow::Done),
                    None => return self.unknown(interp, stmt),
                }
            }
            match self.statements(interp, body)? {
                Flow::Done => {}
                Flow::Continue(l) if ours(&l) => {}
                Flow::Exit(l) if ours(&l) => return Ok(Flow::Done),
                // The remaining iterations may run.
                Flow::Unknown => {
                    self.unknown(interp, stmt)?;
                    return Ok(Flow::Unknown);
                }
                other => return Ok(other),
            }
        }
        self.unknown(interp, stmt)
    }

    /// `CASE` (exec_stmt_case): the first WHEN that holds selects its
    /// statements; with none, and no ELSE, it fails.
    fn case_statement(
        &mut self,
        interp: &mut PgCatalog,
        stmt: &Stmt,
        s: &plpgsql::StmtCase,
    ) -> Result<Flow, DdlError> {
        let before = self.clone();
        if let Some(query) = expr_query(s.t_expr.as_ref()) {
            let value = self.value(interp, query)?;
            // (Its variable takes the type of the value.)
            if let Some(v) = self.variable_mut(s.t_varno) {
                v.ty = value.ty.map(|t| (t, None));
                v.value = value.val;
            }
        }
        for when in &s.case_when_list {
            match self.holds(interp, expr_query(when.expr.as_ref()))? {
                Some(true) => return self.statements(interp, &when.stmts),
                Some(false) => {}
                None => {
                    *self = before;
                    return self.unknown(interp, stmt);
                }
            }
        }
        if !s.have_else {
            return Err(DdlError::UnsupportedDdl("case not found".into()));
        }
        self.statements(interp, &s.else_stmts)
    }

    /// Run a loop over values the analyzer knows, iteration by iteration
    /// (exec_for_query / exec_stmt_foreach_a / exec_stmt_fori).
    fn unroll(
        &mut self,
        interp: &mut PgCatalog,
        label: Option<&String>,
        varno: i32,
        body: &[Stmt],
        bindings: Vec<Binding>,
    ) -> Result<Flow, DdlError> {
        let ours = |l: &Option<String>| l.is_none() || l.as_ref() == label;
        let mark = self.scope.len();
        self.scope.push(varno);
        let flow = self.iterate(interp, varno, body, &bindings, ours);
        self.scope.truncate(mark);
        flow
    }

    /// The iterations of [`Self::unroll`].
    fn iterate(
        &mut self,
        interp: &mut PgCatalog,
        varno: i32,
        body: &[Stmt],
        bindings: &[Binding],
        ours: impl Fn(&Option<String>) -> bool,
    ) -> Result<Flow, DdlError> {
        for (i, binding) in bindings.iter().enumerate() {
            self.bind(interp, varno, binding);
            match self.statements(interp, body)? {
                Flow::Done => {}
                Flow::Continue(l) if ours(&l) => {}
                Flow::Exit(l) if ours(&l) => break,
                Flow::Unknown => {
                    // The remaining iterations may run.
                    let mut found = Uncertain::default();
                    let mut walk = self.clone();
                    for binding in &bindings[i + 1..] {
                        walk.bind(interp, varno, binding);
                        for stmt in body {
                            walk.taint(interp, stmt, &mut found);
                        }
                    }
                    note(interp, &found);
                    return Ok(Flow::Unknown);
                }
                other => return Ok(other),
            }
        }
        Ok(Flow::Done)
    }

    /// `CALL proc(...)` or `DO ...` (exec_stmt_call): the procedure or the
    /// block runs ([`run_sql`]), non-atomically only when this block is;
    /// a CALL's INOUT and OUT arguments' values go to the target
    /// variables. Arguments reading the block's variables make the call
    /// uncertain (a DO's code is a string constant, which reads none).
    fn call(
        &mut self,
        interp: &mut PgCatalog,
        stmt: &Stmt,
        s: &plpgsql::StmtCall,
    ) -> Result<Flow, DdlError> {
        let Some(query) = expr_query(s.expr.as_ref()) else {
            return self.unknown(interp, stmt);
        };
        if self.reads_variables(query) {
            return self.unknown(interp, stmt);
        }
        let atomic = self.atomic;
        let Some(flow) = certainly(interp, query, |interp| run_sql(interp, query, atomic))? else {
            return self.unknown(interp, stmt);
        };
        self.forget_targets(s.target);
        Ok(self.ran_body(flow))
    }

    /// `IF condition THEN ... [ELSIF ...] [ELSE ...] END IF`
    /// (exec_stmt_if): the first condition that holds selects its branch,
    /// as long as the analyzer can decide each condition in turn (see
    /// [`symbolic::truth`]); otherwise the statement is uncertain.
    fn if_statement(
        &mut self,
        interp: &mut PgCatalog,
        stmt: &Stmt,
        s: &plpgsql::StmtIf,
    ) -> Result<Flow, DdlError> {
        let branches = std::iter::once((s.cond.as_ref(), &s.then_body))
            .chain(s.elsif_list.iter().map(|e| (e.cond.as_ref(), &e.stmts)));
        for (cond, body) in branches {
            match self.holds(interp, expr_query(cond))? {
                Some(true) => return self.statements(interp, body),
                Some(false) => {}
                None => return self.unknown(interp, stmt),
            }
        }
        self.statements(interp, &s.else_body)
    }

    /// Run a statement list.
    fn statements(&mut self, interp: &mut PgCatalog, list: &[Stmt]) -> Result<Flow, DdlError> {
        for (i, stmt) in list.iter().enumerate() {
            match self.statement(interp, stmt)? {
                Flow::Done => {}
                Flow::Unknown => {
                    self.uncertain_rest(interp, &list[i + 1..]);
                    return Ok(Flow::Unknown);
                }
                other => return Ok(other),
            }
        }
        Ok(Flow::Done)
    }

    /// `[DECLARE ...] BEGIN ... [EXCEPTION ...] END` (exec_stmt_block): the
    /// declared variables get their defaults, then the body runs — inside a
    /// subtransaction when there are exception handlers.
    fn block(
        &mut self,
        interp: &mut PgCatalog,
        block: &plpgsql::StmtBlock,
    ) -> Result<Flow, DdlError> {
        let handlers = block
            .exceptions
            .as_ref()
            .map(|e| &e.exc_list)
            .filter(|handlers| !handlers.is_empty());
        let mark = self.scope.len();
        self.scope.extend(&block.initvarnos);
        let mut found = Uncertain::default();
        self.default_calls(interp, block, &mut found);
        note(interp, &found);
        let flow = match handlers {
            None => self
                .initialize(interp, block)
                .and_then(|()| self.statements(interp, &block.body)),
            Some(handlers) => self.guarded_block(interp, block, handlers),
        };
        self.scope.truncate(mark);
        let flow = flow?;
        Ok(match flow {
            // `EXIT label` of this block ends it.
            Flow::Exit(Some(label)) if block.label.as_ref() == Some(&label) => Flow::Done,
            flow => flow,
        })
    }

    /// A block with exception handlers.
    fn guarded_block(
        &mut self,
        interp: &mut PgCatalog,
        block: &plpgsql::StmtBlock,
        handlers: &[plpgsql::Exception],
    ) -> Result<Flow, DdlError> {
        let start = interp.snapshot();
        let entry = self.clone();
        let raised_before = std::mem::replace(&mut self.may_raise, false);
        let guarded_before = std::mem::replace(&mut self.guarded, true);
        let result = {
            let _subtransaction = enter_subtransaction();
            self.initialize(interp, block)
                .and_then(|()| self.statements(interp, &block.body))
        };
        self.guarded = guarded_before;
        let may_raise = std::mem::replace(&mut self.may_raise, raised_before);
        match result {
            Ok(flow) if !may_raise && !matches!(flow, Flow::Unknown) => Ok(flow),
            Ok(flow) => {
                // An error the analyzer can't rule out may have been
                // caught: what the body did may have been rolled back, and a
                // handler may have run instead.
                let mut found = Uncertain::default();
                let mut walk = entry.clone();
                for stmt in &block.body {
                    walk.taint(interp, stmt, &mut found);
                }
                let escaping = self.uncertain_handlers(interp, &walk, handlers, &mut found);
                note(interp, &found);
                self.may_raise = true;
                Ok(if escaping { Flow::Unknown } else { flow })
            }
            Err(error) => {
                // exec_stmt_block rolls the subtransaction back, then looks
                // for a handler of the error's condition.
                interp.roll_back_to(&start);
                restore_pending(interp);
                *self = Run {
                    may_raise: self.may_raise,
                    ..entry
                };
                // A duplicate-object error (`42710`, this analyzer's
                // `DuplicateObject`) is known exactly: the handler for
                // `duplicate_object` (or OTHERS) certainly runs — the
                // `DO $$ BEGIN CREATE ROLE x; EXCEPTION WHEN
                // duplicate_object THEN …; END $$` idiom, decided by
                // whether the catalog already holds the role — and with
                // no such handler the error fails the migration, as in
                // PG. The packed SQLSTATE is `MAKE_SQLSTATE` (elog.h).
                let duplicate_object: i32 = "42710"
                    .bytes()
                    .enumerate()
                    .map(|(i, c)| (((c - b'0') & 0x3f) as i32) << (6 * i))
                    .sum();
                // Only a role's duplicate is certainly `duplicate_object`
                // (42710): other objects' already-exists errors carry
                // their own condition (`duplicate_table`'s 42P07, …),
                // which this analyzer's one variant doesn't tell apart.
                let is_duplicate = matches!(&error, DdlError::DuplicateObject(message) if message.starts_with("role \""));
                let matching = handlers.iter().find(|handler| {
                    handler.conditions.iter().any(|c| {
                        c.sqlerrstate == plpgsql::Condition::OTHERS
                            || (is_duplicate
                                && (c.sqlerrstate == duplicate_object
                                    || c.condname.eq_ignore_ascii_case("duplicate_object")))
                    })
                });
                if let Some(handler) = matching {
                    return self.statements(interp, &handler.action);
                }
                if is_duplicate {
                    return Err(error);
                }
                // Whether another specific condition matches the error
                // isn't known: one of the handlers may run, or the error
                // fails the migration.
                let mut found = Uncertain::default();
                let walk = self.clone();
                let escaping = self.uncertain_handlers(interp, &walk, handlers, &mut found);
                note(interp, &found);
                self.may_raise = true;
                Ok(if escaping { Flow::Unknown } else { Flow::Done })
            }
        }
    }

    /// The handlers may run, from the variables `from`: what they may
    /// change goes to `found`, the values they may leave to the variables.
    /// Whether one may leave the block's statement list.
    fn uncertain_handlers(
        &mut self,
        interp: &PgCatalog,
        from: &Run,
        handlers: &[plpgsql::Exception],
        found: &mut Uncertain,
    ) -> bool {
        let mut escaping = false;
        for handler in handlers {
            let mut walk = from.clone();
            for stmt in &handler.action {
                walk.taint(interp, stmt, found);
                escaping |= escapes(stmt);
            }
            self.join_from(&walk);
        }
        self.join_from(from);
        escaping
    }

    /// Block entry (exec_stmt_block): each variable the block declares
    /// gets its DEFAULT — a constant coerced to the variable's type, which
    /// fails on a value the type rejects — or NULL.
    fn initialize(
        &mut self,
        interp: &PgCatalog,
        block: &plpgsql::StmtBlock,
    ) -> Result<(), DdlError> {
        for &varno in &block.initvarnos {
            let Some(variable) = usize::try_from(varno)
                .ok()
                .and_then(|i| self.variables.get(i))
            else {
                continue;
            };
            let value = match variable.default.as_deref() {
                None => Typed::null(),
                Some(default) => {
                    if let Some(type_name) = &variable.type_name {
                        check_constant(interp, default, type_name)?;
                    }
                    self.value(interp, default)?
                }
            };
            let guarded = self.guarded;
            if let Some(v) = self.variable_mut(varno) {
                or_fails(interp, v.assign(&value, interp), ())?;
                // Computing a DEFAULT the analyzer doesn't know may fail,
                // inside the handlers' subtransaction.
                let certain = is_certain(&v.value);
                if guarded && !certain {
                    self.may_raise = true;
                }
            }
        }
        Ok(())
    }

    /// `var := expr` (exec_stmt_assign): a constant is coerced to the
    /// variable's type — a value the type's input function rejects fails.
    /// An assignment to a record's field or an array element leaves the
    /// variable unknown.
    fn assign(
        &mut self,
        interp: &mut PgCatalog,
        stmt: &Stmt,
        s: &plpgsql::StmtAssign,
    ) -> Result<Flow, DdlError> {
        let (Some(query), Some(variable)) = (
            expr_query(s.expr.as_ref()),
            usize::try_from(s.varno)
                .ok()
                .and_then(|i| self.variables.get(i)),
        ) else {
            return self.unknown(interp, stmt);
        };
        let Some(rhs) = assignment_rhs(query, &variable.name) else {
            return self.unknown(interp, stmt);
        };
        if let Some(type_name) = &variable.type_name {
            check_constant(interp, rhs, type_name)?;
        }
        let value = self.value(interp, rhs)?;
        let guarded = self.guarded;
        if let Some(v) = self.variable_mut(s.varno) {
            or_fails(interp, v.assign(&value, interp), ())?;
            // Computing a value the analyzer doesn't know may fail.
            let certain = is_certain(&v.value);
            if guarded && !certain {
                self.may_raise = true;
            }
        }
        Ok(Flow::Done)
    }

    /// The targets of `INTO` get values the analyzer doesn't know: a row's
    /// fields, or the record or variable itself.
    fn forget_targets(&mut self, target: Option<i32>) {
        let Some(target) = target else {
            return;
        };
        let varnos: Vec<i32> = match self.variable_mut(target) {
            Some(Variable {
                fields: Some(fields),
                ..
            }) => fields.clone(),
            Some(_) => vec![target],
            None => return,
        };
        for varno in varnos {
            if let Some(v) = self.variable_mut(varno) {
                v.value = Val::any();
                v.record = None;
            }
        }
    }

    /// What `stmt` may change, were it to run, from the variables' current
    /// values (which it updates to every value it may leave): into
    /// `found`. Nothing is run. Values merge where paths do: after a
    /// branch, and around a loop's body (see [`Self::taint_loop`]).
    fn taint(&mut self, interp: &PgCatalog, stmt: &Stmt, found: &mut Uncertain) {
        // The routines its own expressions call (a SQL statement's are
        // found as it is classified).
        if !matches!(
            stmt,
            Stmt::Execsql(_) | Stmt::Perform(_) | Stmt::Call(_) | Stmt::Block(_)
        ) {
            self.expression_calls(interp, stmt, found);
        }
        match stmt {
            Stmt::Block(b) => self.taint_block(interp, b, found),
            Stmt::Assign(s) => {
                let name = self
                    .variable_mut(s.varno)
                    .map(|v| v.name.clone())
                    .unwrap_or_default();
                let value = expr_query(s.expr.as_ref())
                    .and_then(|q| assignment_rhs(q, &name))
                    .map(|rhs| self.possible(interp, rhs));
                match (value, self.variable_mut(s.varno)) {
                    (Some(value), Some(v)) => v.set(&value, interp),
                    _ => self.forget_targets(Some(s.varno)),
                }
            }
            Stmt::If(s) => {
                // Decided on the variables only: what the catalog holds may
                // differ by now.
                let before = self.clone();
                let mut after = Vec::new();
                let branches = std::iter::once((s.cond.as_ref(), &s.then_body))
                    .chain(s.elsif_list.iter().map(|e| (e.cond.as_ref(), &e.stmts)));
                let mut decided = false;
                for (cond, body) in branches {
                    let truth = expr_query(cond)
                        .and_then(|c| symbolic::truth(&before.later(interp), c).ok().flatten());
                    if truth == Some(false) {
                        continue;
                    }
                    let mut walk = before.clone();
                    for stmt in body {
                        walk.taint(interp, stmt, found);
                    }
                    after.push(walk);
                    if truth == Some(true) {
                        decided = true;
                        break;
                    }
                }
                if !decided {
                    let mut walk = before.clone();
                    for stmt in &s.else_body {
                        walk.taint(interp, stmt, found);
                    }
                    after.push(walk);
                }
                if let Some((first, rest)) = after.split_first() {
                    *self = first.clone();
                    for walk in rest {
                        self.join_from(walk);
                    }
                }
            }
            Stmt::Case(s) => {
                if let Some(v) = self.variable_mut(s.t_varno) {
                    v.value = Val::any();
                }
                let before = self.clone();
                let mut first = true;
                for body in s
                    .case_when_list
                    .iter()
                    .map(|w| &w.stmts)
                    .chain(std::iter::once(&s.else_stmts))
                {
                    let mut walk = before.clone();
                    for stmt in body {
                        walk.taint(interp, stmt, found);
                    }
                    if first {
                        *self = walk;
                        first = false;
                    } else {
                        self.join_from(&walk);
                    }
                }
            }
            Stmt::Loop(s) => self.taint_loop(interp, &s.body, None, found),
            Stmt::While(s) => self.taint_loop(interp, &s.body, None, found),
            Stmt::Fori(s) => {
                let target = s.var.map(|var| (var, Binding::Value(Typed::any())));
                self.taint_loop(interp, &s.body, target, found);
            }
            Stmt::Fors(s) => {
                let target = s.var.map(|var| {
                    let query = expr_query(s.query.as_ref());
                    let rows =
                        query.and_then(|q| symbolic::constant_values_rows(&self.later(interp), q));
                    let binding = match rows {
                        Some(rows) => join_bindings(rows.into_iter().map(Binding::Fields)),
                        None => query
                            .and_then(|q| symbolic::query_record(&self.later(interp), q))
                            .map_or(Binding::Value(Typed::any()), Binding::Fields),
                    };
                    (var, binding)
                });
                self.taint_loop(interp, &s.body, target, found);
            }
            Stmt::Forc(s) => {
                let target = s.var.map(|var| (var, Binding::Value(Typed::any())));
                self.taint_loop(interp, &s.body, target, found);
            }
            Stmt::Dynfors(s) => {
                let target = s.var.map(|var| (var, Binding::Value(Typed::any())));
                self.taint_loop(interp, &s.body, target, found);
            }
            Stmt::ForeachA(s) => {
                let elements = expr_query(s.expr.as_ref())
                    .and_then(|q| symbolic::array_elements(&self.later(interp), q, s.slice));
                let binding = match elements {
                    Some(elements) => join_bindings(elements.into_iter().map(Binding::Value)),
                    None => Binding::Value(Typed::any()),
                };
                self.taint_loop(interp, &s.body, Some((s.varno, binding)), found);
            }
            Stmt::Execsql(s) => {
                if let Some(query) = expr_query(s.sqlstmt.as_ref()) {
                    symbolic::classify_sql(query, self.runner(interp), found);
                }
                if s.into {
                    self.forget_targets(s.target);
                }
            }
            Stmt::Dynexecute(s) => {
                let value = expr_query(s.query.as_ref())
                    .map_or_else(Typed::any, |q| self.possible(interp, q));
                symbolic::classify_dynamic(&value.val, self.runner(interp), found);
                if s.into {
                    self.forget_targets(s.target);
                }
            }
            Stmt::Getdiag(s) => {
                for item in &s.diag_items {
                    self.forget_targets(Some(item.target));
                }
            }
            Stmt::Fetch(s) => self.forget_targets(s.target),
            Stmt::Call(s) => {
                // What the procedure's body may do (a nested block's isn't
                // followed here: it may do anything).
                match expr_query(s.expr.as_ref()) {
                    Some(query) => symbolic::classify_sql(query, self.runner(interp), found),
                    None => found.catalog = true,
                }
                self.forget_targets(s.target);
            }
            Stmt::Perform(s) => {
                if let Some(query) = expr_query(s.expr.as_ref()) {
                    symbolic::classify_sql(query, self.runner(interp), found);
                }
            }
            Stmt::Exit(_)
            | Stmt::Return(_)
            | Stmt::ReturnNext(_)
            | Stmt::ReturnQuery(_)
            | Stmt::Raise(_)
            | Stmt::Assert(_)
            | Stmt::Open(_)
            | Stmt::Close(_)
            | Stmt::Commit(_)
            | Stmt::Rollback(_) => {}
        }
    }

    /// [`Self::taint`] of a block: its variables get their defaults, then
    /// its body and handlers may run.
    fn taint_block(&mut self, interp: &PgCatalog, b: &plpgsql::StmtBlock, found: &mut Uncertain) {
        let mark = self.scope.len();
        self.scope.extend(&b.initvarnos);
        self.default_calls(interp, b, found);
        for &varno in &b.initvarnos {
            let value = self
                .variable_mut(varno)
                .and_then(|v| v.default.clone())
                .map_or_else(Typed::null, |d| self.possible(interp, &d));
            if let Some(v) = self.variable_mut(varno) {
                v.set(&value, interp);
            }
        }
        let entry = self.clone();
        for stmt in &b.body {
            self.taint(interp, stmt, found);
        }
        if let Some(exceptions) = &b.exceptions {
            for varno in [exceptions.sqlstate_varno, exceptions.sqlerrm_varno] {
                self.forget_targets(Some(varno));
            }
            // A handler may run after any part of the body.
            self.join_from(&entry);
            let from = self.clone();
            for handler in &exceptions.exc_list {
                let mut walk = from.clone();
                for stmt in &handler.action {
                    walk.taint(interp, stmt, found);
                }
                self.join_from(&walk);
            }
        }
        self.scope.truncate(mark);
    }

    /// Who the body's statements run as (see [`symbolic::Runner`]).
    fn runner<'a>(&self, interp: &'a PgCatalog) -> symbolic::Runner<'a> {
        symbolic::Runner {
            superuser: self
                .superuser
                .unwrap_or_else(|| symbolic::acts_as_superuser(interp)),
            catalog: Some(interp),
        }
    }

    /// What the routines the expressions of statement `stmt` call may
    /// change (see [`super::calls`]): its own expressions, not its nested
    /// statements'. PG evaluates them; the analyzer doesn't run the
    /// routines (a value it computes runs one on a copy of the catalog).
    fn expression_calls(&self, interp: &PgCatalog, stmt: &Stmt, found: &mut Uncertain) {
        let superuser = self.runner(interp).superuser;
        for text in own_expressions(stmt) {
            super::calls::text_calls(interp, text, superuser, found);
        }
    }

    /// What the routines block `b`'s variables' defaults call may change.
    fn default_calls(&self, interp: &PgCatalog, b: &plpgsql::StmtBlock, found: &mut Uncertain) {
        let superuser = self.runner(interp).superuser;
        for &varno in &b.initvarnos {
            let default = usize::try_from(varno)
                .ok()
                .and_then(|i| self.variables.get(i))
                .and_then(|v| v.default.as_deref());
            if let Some(default) = default {
                super::calls::text_calls(interp, default, superuser, found);
            }
        }
    }

    /// `RAISE` (exec_stmt_raise): below EXCEPTION only a message; at
    /// EXCEPTION the block fails with the message — the format with each
    /// `%` replaced by the next parameter's text, `USING MESSAGE`, the
    /// condition's name or the SQLSTATE.
    fn raise(&self, interp: &PgCatalog, s: &plpgsql::StmtRaise) -> Result<Flow, DdlError> {
        /// `ERROR` (elog.h): RAISE EXCEPTION's level.
        const ERROR: i32 = 21;
        if s.elog_level < ERROR {
            return Ok(Flow::Done);
        }
        // A re-raise (bare RAISE) happens only in a handler.
        let format = s.message.as_deref();
        let condname = s.condname.as_deref();
        if format.is_none() && condname.is_none() && s.options.is_empty() {
            return Ok(Flow::Unknown);
        }
        let text = |expr: Option<&plpgsql::Expr>| -> Result<Option<String>, DdlError> {
            let Some(query) = expr_query(expr) else {
                return Ok(None);
            };
            let value = self.value(interp, query)?.printed(interp);
            Ok(value.map(|v| v.unwrap_or_else(|| "<NULL>".to_owned())))
        };
        let mut message = match format {
            Some(format) => {
                let mut params = s.params.iter();
                let mut out = String::new();
                let mut chars = format.chars().peekable();
                while let Some(c) = chars.next() {
                    if c != '%' {
                        out.push(c);
                    } else if chars.next_if_eq(&'%').is_some() {
                        out.push('%');
                    } else {
                        match text(params.next())? {
                            Some(value) => out.push_str(&value),
                            // A value only running the block would give:
                            // the block fails, with a message the analyzer
                            // can't tell.
                            None => return Ok(Flow::Unknown),
                        }
                    }
                }
                Some(out)
            }
            None => None,
        };
        let mut errcode = None;
        for option in &s.options {
            let value = text(option.expr.as_ref())?;
            match option.opt_type {
                plpgsql::RaiseOptionType::Errcode => match value {
                    Some(code) => errcode = Some(code),
                    None => return Ok(Flow::Unknown),
                },
                plpgsql::RaiseOptionType::Message => match value {
                    Some(text) => message = Some(text),
                    None => return Ok(Flow::Unknown),
                },
                _ => {}
            }
        }
        let message = message
            .or_else(|| condname.map(str::to_owned))
            .or(errcode)
            .unwrap_or_else(|| "P0001".to_owned());
        Err(DdlError::UnsupportedDdl(message))
    }
}

// ─── CALL ───────────────────────────────────────────────────────────────────

/// How deep `CALL`s and `DO` blocks nest before the analyzer stops
/// following them: a deeper one is unknowable (a server runs out of
/// `max_stack_depth` at a depth its configuration decides).
const MAX_CALL_DEPTH: usize = 16;

/// How many procedure bodies and `DO` blocks one top-level statement may
/// run before the rest of them become unknowable — a bound on bodies
/// running several others each, whatever the depth.
const MAX_CALLS: u32 = 1000;

thread_local! {
    /// The bodies running, outermost first: a procedure's, or a `DO`
    /// block's (`None`).
    static CALL_STACK: std::cell::RefCell<Vec<Option<PgProcOid>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The bodies run since the outermost one began.
    static CALLS_RUN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The iterations of loops since then.
    static ITERATIONS_RUN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether a loop may run `n` more iterations.
fn may_iterate(n: usize) -> bool {
    let run = ITERATIONS_RUN.get().saturating_add(n);
    let may = n <= MAX_ITERATIONS && run <= MAX_ALL_ITERATIONS;
    if may {
        ITERATIONS_RUN.set(run);
    }
    may
}

/// Leaves the body [`enter_body`] entered.
struct Leave;

impl Drop for Leave {
    fn drop(&mut self) {
        CALL_STACK.with_borrow_mut(|stack| stack.pop());
    }
}

/// Enter a body — procedure `proc`'s, or a `DO` block's for `None` —
/// unless that would recurse into a procedure already running, nest too
/// deep or run too many: such a body is unknowable.
fn enter_body(proc: Option<PgProcOid>) -> Option<Leave> {
    CALL_STACK.with_borrow_mut(|stack| {
        if stack.is_empty() {
            CALLS_RUN.set(0);
            ITERATIONS_RUN.set(0);
        }
        if stack.len() >= MAX_CALL_DEPTH
            || (proc.is_some() && stack.contains(&proc))
            || CALLS_RUN.get() >= MAX_CALLS
        {
            return None;
        }
        CALLS_RUN.set(CALLS_RUN.get() + 1);
        stack.push(proc);
        Some(Leave)
    })
}

thread_local! {
    /// How many PL/pgSQL blocks with exception handlers are running their
    /// body, each inside a subtransaction (exec_stmt_block's
    /// BeginInternalSubTransaction).
    static SUBTRANSACTIONS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Leaves the subtransaction [`enter_subtransaction`] entered.
struct LeaveSubtransaction;

impl Drop for LeaveSubtransaction {
    fn drop(&mut self) {
        SUBTRANSACTIONS.set(SUBTRANSACTIONS.get() - 1);
    }
}

/// A block with exception handlers starts running its body.
fn enter_subtransaction() -> LeaveSubtransaction {
    SUBTRANSACTIONS.set(SUBTRANSACTIONS.get() + 1);
    LeaveSubtransaction
}

/// Whether a running body's statement runs inside a subtransaction
/// (IsSubTransaction): the body of a block with exception handlers.
pub(crate) fn in_subtransaction() -> bool {
    SUBTRANSACTIONS.get() > 0
}

/// Whether a `DO` block or a procedure's body is running: a statement runs
/// from inside user code, under the executor state of the code running it.
pub(crate) fn running_body() -> bool {
    CALL_STACK.with_borrow(|stack| !stack.is_empty())
}

/// A procedure body the analyzer can run.
enum Body {
    /// `LANGUAGE sql AS '...'`.
    SqlText(String),
    /// `LANGUAGE sql BEGIN ATOMIC ... END`.
    Atomic(std::sync::Arc<AtomicBody>),
    /// `LANGUAGE plpgsql`: the `CREATE PROCEDURE` statement it was compiled
    /// from.
    Plpgsql(String),
}

/// `CALL proc(...)` in a migration (ExecuteCallStmt): the call is checked,
/// then the procedure's body runs as far as it can be known — non-atomically
/// only as a top-level statement outside a transaction block
/// (standard_ProcessUtility's isAtomicContext). What a body the analyzer
/// can't follow throughout may have changed stays recorded in the catalog,
/// as for a `DO` block.
pub(crate) fn call(interp: &mut PgCatalog, stmt: &ast::Node) -> Result<(), DdlError> {
    super::dml::check_executed(interp, stmt)?;
    let Some((proc, body)) = procedure_body(interp, stmt) else {
        call_not_run(interp, stmt);
        return Ok(());
    };
    let atomic = interp.in_transaction_block;
    let pending = Pending::enter();
    record_arguments(interp, stmt);
    run_body(interp, &proc, &body, atomic)?;
    let found = pending.finish();
    record(interp, &found);
    Ok(())
}

/// A `CALL` inside a running body (a PL/pgSQL `CALL`, a SQL body's
/// statement): checked, then run. What a procedure the analyzer can't run
/// may change is recorded instead (see [`call_not_run`]).
fn run_call(interp: &mut PgCatalog, stmt: &ast::Node, atomic: bool) -> Result<Flow, DdlError> {
    super::dml::check_executed(interp, stmt)?;
    match procedure_body(interp, stmt) {
        Some((proc, body)) => {
            record_arguments(interp, stmt);
            run_body(interp, &proc, &body, atomic)
        }
        None if call_not_run(interp, stmt) => Ok(Flow::Unknown),
        None => Ok(Flow::Done),
    }
}

/// A `CALL` of a procedure the analyzer doesn't run (`SECURITY DEFINER`, a
/// `SET` clause, a body in another language): what it and the routines its
/// arguments call may change is recorded (see [`super::calls`]). Whether
/// anything was.
fn call_not_run(interp: &mut PgCatalog, stmt: &ast::Node) -> bool {
    super::calls::record_statement(interp, stmt, &[])
}

/// What the routines the arguments of `CALL` statement `stmt` call may
/// change, its procedure being run.
fn record_arguments(interp: &mut PgCatalog, stmt: &ast::Node) {
    let ast::Node::CallStmt(call) = stmt else {
        return;
    };
    let ran: Vec<*const ast::FuncCall> = call
        .funccall
        .as_deref()
        .map(std::ptr::from_ref)
        .into_iter()
        .collect();
    super::calls::record_statement(interp, stmt, &ran);
}

/// The procedure `stmt` calls and its body, when the analyzer can run it: a
/// `LANGUAGE sql` or `plpgsql` procedure the migrations created, without
/// `SECURITY DEFINER` or `SET` clauses (fmgr_security_definer runs those
/// under another identity or settings, atomically).
fn procedure_body(interp: &PgCatalog, stmt: &ast::Node) -> Option<(PgProc, Body)> {
    let ast::Node::CallStmt(call) = stmt else {
        return None;
    };
    let oid = crate::resolve::call_target(call, interp)?;
    let proc = interp.pg_proc.get(&oid)?;
    if proc.prokind != ProKind::Procedure || interp.procs_with_config.contains(&oid) {
        return None;
    }
    let routine = interp.routine_bodies.get(&oid)?;
    if routine.security_definer {
        return None;
    }
    let body = match (routine.language.as_str(), &routine.source) {
        ("sql", RoutineSource::SqlText(text)) => Body::SqlText(text.clone()),
        ("sql", RoutineSource::SqlStandard(_)) => Body::Atomic(routine.atomic_body.clone()?),
        ("plpgsql", RoutineSource::Plpgsql { create_sql }) => Body::Plpgsql(create_sql.clone()),
        _ => return None,
    };
    Some((proc.clone(), body))
}

/// Run a procedure's body, unless that would recurse into a procedure
/// already running or nest too deep: such a call may change anything.
/// [`Flow::Unknown`] when what the body did is uncertain (and recorded so).
fn run_body(
    interp: &mut PgCatalog,
    proc: &PgProc,
    body: &Body,
    atomic: bool,
) -> Result<Flow, DdlError> {
    let Some(_leave) = enter_body(Some(proc.oid)) else {
        return unknowable(interp);
    };
    // The body's statements are parsed from its own text, not the
    // migration.
    let _barrier = crate::error::DiagContextGuard::barrier();
    let flow = match body {
        Body::SqlText(text) => run_sql_body(interp, proc, text)?,
        Body::Atomic(atomic_body) => run_atomic_body(interp, proc, atomic_body)?,
        Body::Plpgsql(create_sql) => run_plpgsql_body(interp, create_sql, atomic)?,
    };
    // The body's RETURN ends the procedure, not its caller.
    Ok(match flow {
        Flow::Unknown => Flow::Unknown,
        _ => Flow::Done,
    })
}

/// A PL/pgSQL procedure's body, as a `DO` block runs (plpgsql_exec_function):
/// its arguments — OUT ones included, which a procedure takes too — are
/// values the analyzer doesn't know, so what reads them is uncertain.
fn run_plpgsql_body(
    interp: &mut PgCatalog,
    create_sql: &str,
    atomic: bool,
) -> Result<Flow, DdlError> {
    run_plpgsql_routine(interp, create_sql, atomic, &[]).map(|(flow, _)| flow)
}

/// [`run_plpgsql_body`] of a routine whose first arguments have the values
/// `args` (the rest unknown), with the value its `RETURN` certainly gave.
fn run_plpgsql_routine(
    interp: &mut PgCatalog,
    create_sql: &str,
    atomic: bool,
    args: &[Typed],
) -> Result<(Flow, Option<Typed>), DdlError> {
    let Ok(parsed) = typedpg_pg_query::parse_plpgsql_with_catalog(create_sql, &*interp) else {
        return unknowable(interp).map(|flow| (flow, None));
    };
    let Some(function) = parsed.first() else {
        return unknowable(interp).map(|flow| (flow, None));
    };
    let Some(action) = &function.action else {
        return unknowable(interp).map(|flow| (flow, None));
    };
    let mut run = Run {
        variables: variables(function),
        atomic,
        arguments: true,
        may_raise: false,
        guarded: false,
        scope: Vec::new(),
        returned: None,
        superuser: None,
    };
    for (i, &varno) in function.fn_argvarnos.iter().enumerate() {
        if let Some(v) = usize::try_from(varno)
            .ok()
            .and_then(|i| run.variables.get_mut(i))
        {
            v.set(args.get(i).unwrap_or(&Typed::any()), interp);
        }
    }
    let flow = run.block(interp, action)?;
    let flow = if run.may_raise { Flow::Unknown } else { flow };
    Ok((flow, run.returned))
}

/// A PL/pgSQL function the migrations created that `call` names, which the
/// analyzer can run: one candidate of its name and argument count, without
/// `SECURITY DEFINER` and with no `SET` clause but `search_path`'s. With
/// its `CREATE FUNCTION` statement and the path its `SET` clause gives.
fn plpgsql_function(
    interp: &PgCatalog,
    call: &ast::FuncCall,
) -> Option<(PgProc, String, Option<Vec<String>>)> {
    if call.agg_star
        || call.agg_distinct
        || call.over.is_some()
        || call.func_variadic
        || call
            .args
            .iter()
            .any(|a| matches!(a, Some(ast::Node::NamedArgExpr(_))))
    {
        return None;
    }
    let names: Vec<&str> = call
        .funcname
        .iter()
        .filter_map(|n| super::util::node_string(n.as_ref()))
        .collect();
    let (schema, name) = match names.as_slice() {
        [schema, name] => (Some(*schema), *name),
        [name] => (None, *name),
        _ => return None,
    };
    let mut candidates = interp
        .find_functions(schema, name)
        .into_iter()
        .filter(|p| p.prokind == ProKind::Function && p.proargtypes.len() == call.args.len());
    let proc = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    let routine = interp.routine_bodies.get(&proc.oid)?;
    if routine.security_definer {
        return None;
    }
    let RoutineSource::Plpgsql { create_sql } = &routine.source else {
        return None;
    };
    let search_path = if interp.procs_with_config.contains(&proc.oid) {
        Some(search_path_clause(create_sql)?)
    } else {
        None
    };
    Some((proc.clone(), create_sql.clone(), search_path))
}

/// The path a routine's only `SET` clause, `SET search_path = ...`, gives;
/// `None` for any other clause.
fn search_path_clause(create_sql: &str) -> Option<Vec<String>> {
    let parsed = typedpg_pg_query::parse(create_sql).ok()?;
    let Some(ast::Node::CreateFunctionStmt(create)) = parsed.tree.stmts.first()?.stmt.as_ref()
    else {
        return None;
    };
    let mut path = None;
    for option in &create.options {
        let Some(ast::Node::DefElem(de)) = option.as_ref() else {
            continue;
        };
        if de.defname != "set" {
            continue;
        }
        let Some(ast::Node::VariableSetStmt(set)) = de.arg.as_ref() else {
            return None;
        };
        if !set.name.eq_ignore_ascii_case("search_path")
            || set.kind != ast::VariableSetKind::VarSetValue
        {
            return None;
        }
        path = Some(super::session::search_path_args(set)?);
    }
    path
}

/// The arguments of a call, as far as the analyzer knows them.
fn call_arguments(interp: &PgCatalog, call: &ast::FuncCall) -> Vec<Typed> {
    struct Constants<'a>(&'a PgCatalog);
    impl symbolic::Scope for Constants<'_> {
        fn variable(&self, _: &str) -> Option<Typed> {
            None
        }
        fn field(&self, _: &str, _: &str) -> Option<Typed> {
            None
        }
        fn interp(&self) -> &PgCatalog {
            self.0
        }
        fn catalog(&self) -> Option<&PgCatalog> {
            Some(self.0)
        }
    }
    call.args
        .iter()
        .map(|a| {
            a.as_ref()
                .and_then(|a| symbolic::eval_node(&Constants(interp), a).ok())
                .unwrap_or_else(Typed::any)
        })
        .collect()
}

/// A migration's `SELECT f(...)` — or a body's `PERFORM f(...)` — of a
/// PL/pgSQL function the migrations created (see [`plpgsql_function`]):
/// its body runs as a procedure's does ([`call`]), atomically, under its
/// `SET search_path`, its arguments the values the call passes, as far as
/// the analyzer knows them (pgmq's `SELECT pgmq.create('orders')` creates
/// the queue's tables). Whether the body ran (not when the analyzer can't
/// run it).
pub(crate) fn select_call(interp: &mut PgCatalog, call: &ast::FuncCall) -> Result<bool, DdlError> {
    let Some((proc, create_sql, search_path)) = plpgsql_function(interp, call) else {
        return Ok(false);
    };
    let args = call_arguments(interp, call);
    let pending = (!running_body()).then(Pending::enter);
    let saved = search_path.map(|path| interp.replace_search_path(path));
    let result = match enter_body(Some(proc.oid)) {
        Some(_leave) => {
            let _barrier = crate::error::DiagContextGuard::barrier();
            run_plpgsql_routine(interp, &create_sql, true, &args).map(drop)
        }
        None => unknowable(interp).map(drop),
    };
    if let Some(saved) = saved {
        interp.restore_scoped_search_path(saved);
    }
    if let Some(pending) = pending {
        let found = pending.finish();
        record(interp, &found);
    }
    result.map(|()| true)
}

/// What calling a PL/pgSQL routine whose `CREATE` statement is
/// `create_sql` may change, its arguments and every value it reads unknown,
/// run as a certain superuser when `superuser` (see
/// [`super::calls::routine_effects`]): every statement of its body may
/// run. A body that doesn't compile may change anything.
pub(crate) fn plpgsql_effects(
    interp: &PgCatalog,
    create_sql: &str,
    superuser: bool,
    found: &mut Uncertain,
) {
    let Ok(parsed) = typedpg_pg_query::parse_plpgsql_with_catalog(create_sql, interp) else {
        found.catalog = true;
        return;
    };
    let Some(function) = parsed.first() else {
        found.catalog = true;
        return;
    };
    let Some(action) = &function.action else {
        return;
    };
    let mut run = Run {
        variables: variables(function),
        atomic: true,
        arguments: true,
        may_raise: false,
        guarded: false,
        scope: Vec::new(),
        returned: None,
        superuser: Some(superuser),
    };
    for variable in &mut run.variables {
        variable.value = Val::any();
    }
    run.taint_block(interp, action, found);
}

/// A function [`function_value`] runs.
pub(crate) struct Followable {
    proc: PgProc,
    create_sql: String,
    search_path: Option<Vec<String>>,
}

/// The PL/pgSQL function `call` names (see [`plpgsql_function`]).
pub(crate) fn followable(interp: &PgCatalog, call: &ast::FuncCall) -> Option<Followable> {
    let (proc, create_sql, search_path) = plpgsql_function(interp, call)?;
    Some(Followable {
        proc,
        create_sql,
        search_path,
    })
}

/// The value the function returns, its arguments `args`: known when running
/// its body on a copy of the catalog certainly returns one (pgmq's
/// `format_table_name`). What the body does to the catalog is not kept.
pub(crate) fn function_value(interp: &PgCatalog, function: &Followable, args: &[Typed]) -> Typed {
    let mut scratch = interp.clone();
    let pending = Pending::enter();
    if let Some(path) = &function.search_path {
        scratch.replace_search_path(path.clone());
    }
    let returned = match enter_body(Some(function.proc.oid)) {
        Some(_leave) => {
            let _barrier = crate::error::DiagContextGuard::barrier();
            run_plpgsql_routine(&mut scratch, &function.create_sql, true, args)
                .ok()
                .and_then(|(_, returned)| returned)
        }
        None => None,
    };
    drop(pending.finish());
    let ty = function.proc.prorettype;
    let returned = returned.unwrap_or_else(Typed::any);
    Typed::of(
        ty,
        returned
            .assigned_to((ty, None), interp)
            .unwrap_or_else(|_| Val::any()),
    )
}

/// What may fail in trigger function `function`'s body (a `LANGUAGE
/// plpgsql` one; `None` for another), for a trigger firing it: the error
/// it raises every time it runs, when running it as far as it can be known
/// statically reaches one (a `RAISE EXCEPTION` before any statement whose
/// effect depends on the row, a statement that fails) — the row's values
/// and the trigger's variables are unknown — and the statements that may
/// raise one depending on the data, as their text: `RAISE` at `EXCEPTION`
/// level, `ASSERT`, `INTO STRICT` and dynamic `EXECUTE`.
pub(crate) fn trigger_body_outcome(
    interp: &PgCatalog,
    function: PgProcOid,
) -> Option<(Option<String>, std::collections::BTreeSet<String>)> {
    /// `ERROR` (elog.h): RAISE EXCEPTION's level.
    const ERROR: i32 = 21;
    let routine = interp.routine_bodies.get(&function)?;
    let ("plpgsql", RoutineSource::Plpgsql { create_sql }) =
        (routine.language.as_str(), &routine.source)
    else {
        return None;
    };
    let parsed = typedpg_pg_query::parse_plpgsql_with_catalog(create_sql, interp).ok()?;
    let compiled = parsed.first()?;
    let action = compiled.action.as_ref()?;
    let mut sites = std::collections::BTreeSet::new();
    let text = |expr: Option<&plpgsql::Expr>| expr_query(expr).unwrap_or_default().to_owned();
    crate::privileges::walk_plpgsql_block(action, &mut |stmt| match stmt {
        Stmt::Raise(s) if s.elog_level >= ERROR => {
            let params: Vec<String> = s.params.iter().map(|p| text(Some(p))).collect();
            sites.insert(format!(
                "RAISE {} {} {}",
                s.condname.as_deref().unwrap_or_default(),
                s.message.as_deref().unwrap_or_default(),
                params.join(", ")
            ));
        }
        Stmt::Assert(s) => {
            sites.insert(format!("ASSERT {}", text(s.cond.as_ref())));
        }
        Stmt::Execsql(s) if s.strict => {
            sites.insert(format!("STRICT {}", text(s.sqlstmt.as_ref())));
        }
        Stmt::Dynexecute(s) => {
            sites.insert(format!("EXECUTE {}", text(s.query.as_ref())));
        }
        _ => {}
    });
    // Run on a copy: what the body's statements do to the catalog is no
    // migration's.
    let mut scratch = interp.clone();
    let always = {
        let _barrier = crate::error::DiagContextGuard::barrier();
        let mut run = Run {
            variables: variables(compiled),
            atomic: true,
            arguments: true,
            may_raise: false,
            guarded: false,
            scope: Vec::new(),
            returned: None,
            superuser: None,
        };
        for variable in &mut run.variables {
            variable.value = Val::any();
        }
        match enter_body(Some(function)) {
            Some(_leave) => run.block(&mut scratch, action).err(),
            None => None,
        }
    };
    let always = always.map(|e| {
        let message = e.to_string();
        message.lines().next().unwrap_or_default().trim().to_owned()
    });
    Some((always, sites))
}

/// SQL `sql` a running PL/pgSQL body executes through SPI (a constant
/// `EXECUTE`, a `CALL` or `DO`): its statements apply as a migration's
/// do, a `CALL` running its procedure and a `DO` its block, atomically
/// when `atomic`. [`Flow::Unknown`] when one of those was uncertain.
fn run_sql(interp: &mut PgCatalog, sql: &str, atomic: bool) -> Result<Flow, DdlError> {
    // The statements' locations are offsets into `sql`, not the migration.
    let _barrier = crate::error::DiagContextGuard::barrier();
    let parsed = super::parse(sql)?;
    let mut uncertain = false;
    for raw in &parsed.tree.stmts {
        let Some(stmt) = raw.stmt.as_ref() else {
            continue;
        };
        refuse_copy_to_or_from_client(Some(stmt))?;
        let mut flow = Flow::Done;
        super::with_statement_sql(interp, sql, raw, |interp| {
            match stmt {
                ast::Node::CallStmt(_) => flow = run_call(interp, stmt, atomic)?,
                ast::Node::DoStmt(_) => flow = run_nested_do(interp, stmt, atomic)?,
                _ => super::apply_statement(interp, stmt)?,
            }
            Ok(())
        })?;
        if let Flow::Unknown = flow {
            uncertain = true;
        }
    }
    Ok(if uncertain { Flow::Unknown } else { Flow::Done })
}

/// A `LANGUAGE sql` procedure's string body: its statements run in order,
/// each parsed and analyzed once the ones before it ran
/// (prepare_next_query), so one sees what they created. A statement the
/// analyzer can't run records what it may change, and the rest run.
fn run_sql_body(interp: &mut PgCatalog, proc: &PgProc, text: &str) -> Result<Flow, DdlError> {
    let parsed = super::parse(text)?;
    let params = Params::of(interp, proc);
    let mut uncertain = false;
    for raw in &parsed.tree.stmts {
        let Some(stmt) = raw.stmt.as_ref() else {
            continue;
        };
        let mut flow = Flow::Done;
        let may_fail_on = interp.roles.uncertain.unfollowable().is_some();
        let ran = uncertain_unless(interp, may_fail_on, |interp| {
            super::with_statement_sql(interp, text, raw, |interp| {
                flow = sql_body_statement(interp, stmt, &params)?;
                Ok(())
            })
        })?;
        if ran.is_none() {
            let mut found = Uncertain::default();
            symbolic::classify_statement(stmt, symbolic::Runner::of(interp), &mut found);
            note(interp, &found);
            uncertain = true;
        }
        if let Flow::Unknown = flow {
            uncertain = true;
        }
    }
    Ok(if uncertain { Flow::Unknown } else { Flow::Done })
}

/// One statement of a SQL procedure's string body.
fn sql_body_statement(
    interp: &mut PgCatalog,
    stmt: &ast::Node,
    params: &Params,
) -> Result<Flow, DdlError> {
    // init_execution_state's checks of each statement.
    match stmt {
        ast::Node::TransactionStmt(_) => {
            return Err(DdlError::UnsupportedDdl(format!(
                "{} is not allowed in an SQL function",
                super::cmdtag::command_tag(stmt)
            )));
        }
        ast::Node::CopyStmt(copy) if copy.filename.is_empty() => {
            return Err(DdlError::UnsupportedDdl(
                "cannot COPY to/from client in an SQL function".into(),
            ));
        }
        _ => {}
    }
    if params.read_by(stmt) {
        // A query reading the arguments is analyzed with them as values of
        // their types; anything else reading them may change what it
        // would with any arguments.
        if !is_query(stmt) || params.polymorphic {
            let mut found = Uncertain::default();
            symbolic::classify_statement(stmt, symbolic::Runner::of(interp), &mut found);
            note(interp, &found);
            return Ok(Flow::Unknown);
        }
        super::dml::verdict(params.check_executed(interp, stmt))?;
        super::calls::record_statement(interp, stmt, &[]);
        return Ok(Flow::Done);
    }
    match stmt {
        // A SQL function's statements run atomically.
        ast::Node::CallStmt(_) => run_call(interp, stmt, true),
        ast::Node::DoStmt(_) => run_nested_do(interp, stmt, true),
        _ if !statement_runs_in_a_function(interp, stmt) => Ok(Flow::Unknown),
        _ => {
            super::apply_statement(interp, stmt)?;
            Ok(Flow::Done)
        }
    }
}

/// A procedure's `BEGIN ATOMIC` body: queries PG stored resolved at
/// CREATE PROCEDURE (interpret_AS_clause takes no other statement),
/// analyzed again along the search path they were resolved with. A name
/// that no longer resolves, or resolves differently, says nothing about
/// the stored statement (it names its objects by OID): only an error
/// outside the name-resolution classes (SQLSTATE classes 42 and 3F) is
/// certain; the others make the body's outcome uncertain (its queries
/// change no catalog).
fn run_atomic_body(
    interp: &mut PgCatalog,
    proc: &PgProc,
    body: &AtomicBody,
) -> Result<Flow, DdlError> {
    let params = Params::of(interp, proc);
    // What the routines its queries call, the triggers they fire, may
    // change: whichever of them runs.
    for stmt in &body.statements {
        super::calls::record_statement(interp, stmt, &[]);
    }
    for stmt in &body.statements {
        if !is_query(stmt) || (params.polymorphic && params.read_by(stmt)) {
            let mut found = Uncertain::default();
            symbolic::classify_statement(stmt, symbolic::Runner::of(interp), &mut found);
            note(interp, &found);
            return Ok(Flow::Unknown);
        }
        let session = std::mem::replace(&mut interp.search_path, body.search_path.clone());
        let analyzed = params.check_executed(interp, stmt);
        interp.search_path = session;
        if let Err(e) = &analyzed
            && e.sqlstate()
                .is_none_or(|code| code.starts_with("42") || code.starts_with("3F"))
        {
            return Ok(Flow::Unknown);
        }
        super::dml::verdict(analyzed)?;
    }
    Ok(Flow::Done)
}

/// A query: what a SQL function's statements are analyzed as.
fn is_query(stmt: &ast::Node) -> bool {
    matches!(
        stmt,
        ast::Node::SelectStmt(_)
            | ast::Node::InsertStmt(_)
            | ast::Node::UpdateStmt(_)
            | ast::Node::DeleteStmt(_)
            | ast::Node::MergeStmt(_)
    )
}

/// A SQL procedure's input parameters, as its body's statements see them
/// (sql_fn_parser_setup): `$n`, or the name, also qualified by the
/// procedure's.
struct Params {
    procedure: String,
    inputs: Vec<(String, PgTypeOid)>,
    /// A parameter of a polymorphic type: its type is the call's.
    polymorphic: bool,
}

impl Params {
    fn of(interp: &PgCatalog, proc: &PgProc) -> Self {
        let inputs = super::function_body::input_params(proc);
        let polymorphic = inputs.iter().any(|(_, t)| {
            interp
                .pg_type
                .get(t)
                .is_some_and(|ty| ty.typtype == TypType::Pseudo)
        });
        Params {
            procedure: proc.proname.clone(),
            inputs,
            polymorphic,
        }
    }

    /// Whether `stmt` may read a parameter: a `$n`, or a column reference
    /// spelling a parameter's (or the procedure's) name.
    fn read_by(&self, stmt: &ast::Node) -> bool {
        stmt.nodes().any(|(node, _)| match node {
            typedpg_pg_query::NodeRef::ParamRef(_) => true,
            typedpg_pg_query::NodeRef::ColumnRef(c) => c.fields.iter().any(|f| {
                matches!(f, Some(ast::Node::String(s))
                    if s.sval == self.procedure
                        || self.inputs.iter().any(|(name, _)| *name == s.sval))
            }),
            _ => false,
        })
    }

    /// [`super::dml::check_executed`] with the parameters bound as values of
    /// their types the analyzer doesn't know.
    fn check_executed(
        &self,
        interp: &PgCatalog,
        stmt: &ast::Node,
    ) -> Result<
        (
            Vec<crate::resolve::RawColumn>,
            Vec<crate::resolve::RawParam>,
        ),
        AnalyzeError,
    > {
        let types: Vec<PgTypeOid> = self.inputs.iter().map(|(_, t)| *t).collect();
        let namespace = crate::expr::SqlFunctionParams {
            name: self.procedure.clone(),
            params: self.inputs.clone(),
            locals: Vec::new(),
        };
        crate::resolve::analyze_executed(interp, stmt, || {
            crate::expr::with_sql_function_params(namespace, || {
                crate::resolve::analyze_raw_node_with_param_types(interp, stmt, &types)
            })
        })
    }
}

/// Statements a PL/pgSQL block can't run the way a migration does: those
/// PreventInTransactionBlock / RequireTransactionBlock refuse from a
/// function, WAIT (top level only, PostgreSQL 19), and transaction control
/// (only a non-atomic DO may commit).
fn runs_in_a_function(interp: &PgCatalog, sql: &str) -> bool {
    let Ok(parsed) = typedpg_pg_query::parse(sql) else {
        return true;
    };
    parsed.tree.stmts.iter().all(|raw| {
        raw.stmt
            .as_ref()
            .is_none_or(|stmt| statement_runs_in_a_function(interp, stmt))
    })
}

/// _SPI_execute_plan: a COPY to or from the client (no file name) is
/// SPI_ERROR_COPY, which PL/pgSQL reports before the COPY runs.
fn refuse_copy_to_or_from_client(stmt: Option<&ast::Node>) -> Result<(), DdlError> {
    match stmt {
        Some(ast::Node::CopyStmt(copy)) if copy.filename.is_empty() => Err(
            DdlError::UnsupportedDdl("cannot COPY to/from client in PL/pgSQL".into()),
        ),
        _ => Ok(()),
    }
}

/// [`runs_in_a_function`] for one parsed statement. What
/// PreventInTransactionBlock refuses runs, to its error
/// ([`super::txblock::check_in_body`]), and so does REINDEX, which refuses
/// a partitioned relation the same way once it has found it.
fn statement_runs_in_a_function(interp: &PgCatalog, stmt: &ast::Node) -> bool {
    if !matches!(stmt, ast::Node::TransactionStmt(_))
        && super::txblock::forbidden_in_block(interp, stmt).is_some()
    {
        return true;
    }
    !(matches!(
        stmt,
        ast::Node::TransactionStmt(_)
            | ast::Node::VacuumStmt(_)
            | ast::Node::RepackStmt(_)
            | ast::Node::WaitStmt(_)
            | ast::Node::CreatedbStmt(_)
            | ast::Node::DropdbStmt(_)
            | ast::Node::CreateTableSpaceStmt(_)
            | ast::Node::DropTableSpaceStmt(_)
            | ast::Node::AlterSystemStmt(_)
            | ast::Node::LockStmt(_)
            | ast::Node::DeclareCursorStmt(_)
    ) || matches!(stmt, ast::Node::IndexStmt(i) if i.concurrent)
        // DISCARD TEMP drops temporary tables the analyzer doesn't follow
        // (PLANS and SEQUENCES change nothing it reads).
        || matches!(stmt, ast::Node::DiscardStmt(d) if d.target == ast::DiscardMode::DiscardTemp))
}

/// A constant coerced to `type_name`: what the type's input function
/// rejects fails, with its message.
fn check_constant(interp: &PgCatalog, constant: &str, type_name: &str) -> Result<(), DdlError> {
    let literal = typedpg_pg_query::scan(constant)
        .is_ok_and(|s| matches!(s.tokens.as_slice(), [t] if t.token == Token::Sconst));
    if !literal {
        return Ok(());
    }
    let sql = format!("SELECT CAST({constant} AS {type_name})");
    let Ok(parsed) = typedpg_pg_query::parse(&sql) else {
        return Ok(());
    };
    let Some(stmt) = parsed.tree.stmts.first().and_then(|s| s.stmt.as_ref()) else {
        return Ok(());
    };
    super::dml::check_statement(interp, stmt)
}

#[cfg(test)]
mod tests {
    use crate::pg_catalog::PgCatalog;

    #[test]
    fn deeply_nested_blocks_run() {
        // 500 nested blocks: the innermost statement runs. (PL/pgSQL's
        // grammar takes up to 3,330; a server running them hits
        // max_stack_depth well before that, at a depth its configuration
        // decides.)
        let n = 500;
        let sql = format!(
            "DO $$ BEGIN {}CREATE TABLE t (a int);{} END $$",
            "BEGIN ".repeat(n),
            " END;".repeat(n)
        );
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(&sql).unwrap();
        let err = db.apply_sql("CREATE TABLE t (a int)").unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
    }
}
