//! The values a `DO` block's variables hold, as far as the analyzer can
//! know them without running the block, and what a statement it can't run
//! may change (see [`super::do_block`] and [`super::uncertain`]).
//!
//! An expression is evaluated by [`crate::eval`], over the values its
//! variables have and what it asks of the catalog
//! ([`Reads`]: `current_schema()`, a role's `EXISTS`). A value is a set of
//! possible constants — one when it is known — or, where that doesn't tell, a
//! string with unknown parts ([`Val`]): the literal pieces of a `format()` or
//! a concatenation around the parts the analyzer doesn't know. That is
//! enough to tell what an `EXECUTE format('GRANT %s ON %s TO %I', ...)`
//! can do — grant to the role the last argument names — without knowing
//! the privilege or the object. Nothing here evaluates a query: a condition
//! reading the catalog is decided only for the few catalog views whose rows
//! the analyzer's catalog holds directly (roles, publications), when the name
//! it reads is the view's.

use typedpg_pg_query::ast::{self, Node};

use super::uncertain::Uncertain;
use crate::eval::{self, Array, Fact, Failure, Outcome};
use crate::oid::PgTypeOid;
use crate::pg_catalog::{PgCatalog, oid};

/// How many alternatives a value or an `EXECUTE`d string is followed with
/// before the analyzer treats it as unknown.
const MAX_ALTERNATIVES: usize = 64;

/// A value: one of a few constants (`None` is NULL), as [`Outcome::Value`]
/// has them — a single one when it is known — or a string with unknown
/// parts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Val {
    OneOf(Vec<Option<String>>),
    Text(Vec<Piece>),
    /// An array of strings some of which have unknown parts.
    Array(Vec<Val>),
}

/// A part of a string [`Val`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Piece {
    Lit(String),
    Hole(Hole),
}

/// An unknown part of a string.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Hole {
    /// Anything: raw text the code pastes in, which may close a literal or
    /// a statement and add any other.
    Any,
    /// Any text the code quoted itself (`quote_ident`, `quote_literal`,
    /// `quote_nullable`, `format`'s `%I` and `%L`): one name or one value.
    Quoted,
    /// One of these texts.
    OneOf(Vec<String>),
    /// A routine's definition (`pg_get_functiondef`), possibly with some of
    /// its text replaced: a `CREATE OR REPLACE` of an existing routine.
    FunctionDef,
}

impl Val {
    pub(crate) fn any() -> Val {
        Val::Text(vec![Piece::Hole(Hole::Any)])
    }

    pub(crate) fn known(value: Option<String>) -> Val {
        Val::OneOf(vec![value])
    }

    /// The value, when it is known.
    pub(crate) fn as_known(&self) -> Option<&Option<String>> {
        match self {
            Val::OneOf(values) if values.len() == 1 => values.first(),
            _ => None,
        }
    }

    /// A value that is `self` or `other`.
    pub(crate) fn join(&self, other: &Val) -> Val {
        if self == other {
            return self.clone();
        }
        match (self, other) {
            (Val::OneOf(a), Val::OneOf(b)) => Val::one_of(a.iter().chain(b).cloned()),
            _ => Val::any(),
        }
    }

    /// One of `values`.
    fn one_of(values: impl Iterator<Item = Option<String>>) -> Val {
        let mut all: Vec<Option<String>> = Vec::new();
        for v in values {
            if !all.contains(&v) {
                all.push(v);
            }
        }
        if all.len() > MAX_ALTERNATIVES {
            Val::any()
        } else {
            Val::OneOf(all)
        }
    }

    /// The string as pieces, NULL as the empty string (`format`'s `%s`).
    fn pieces(&self) -> Vec<Piece> {
        match self {
            Val::OneOf(values) => {
                let mut texts: Vec<String> = values
                    .iter()
                    .map(|v| v.clone().unwrap_or_default())
                    .collect();
                texts.dedup();
                match texts.len() {
                    1 => vec![Piece::Lit(texts.remove(0))],
                    _ => vec![Piece::Hole(Hole::OneOf(texts))],
                }
            }
            Val::Text(pieces) => pieces.clone(),
            Val::Array(_) => vec![Piece::Hole(Hole::Any)],
        }
    }

    fn from_pieces(pieces: Vec<Piece>) -> Val {
        let mut out: Vec<Piece> = Vec::new();
        for piece in pieces {
            match (out.last_mut(), piece) {
                (_, Piece::Lit(text)) if text.is_empty() => {}
                (Some(Piece::Lit(last)), Piece::Lit(text)) => last.push_str(&text),
                (_, piece) => out.push(piece),
            }
        }
        match out.as_slice() {
            [] => Val::known(Some(String::new())),
            [Piece::Lit(text)] => Val::known(Some(text.clone())),
            [Piece::Hole(Hole::OneOf(texts))] => Val::one_of(texts.iter().cloned().map(Some)),
            _ => Val::Text(out),
        }
    }
}

/// A type and its modifier.
pub(crate) type Type = (PgTypeOid, Option<i32>);

/// A value and its type, where known: a string's, whatever its type, when
/// only that is.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Typed {
    pub(crate) val: Val,
    pub(crate) ty: Option<PgTypeOid>,
}

/// The types whose values are strings.
fn is_string(t: PgTypeOid) -> bool {
    [oid::TEXT, oid::VARCHAR, oid::NAME, oid::BPCHAR].contains(&t)
}

impl Typed {
    /// Of type `ty`.
    pub(crate) fn of(ty: PgTypeOid, val: Val) -> Typed {
        Typed { val, ty: Some(ty) }
    }

    pub(crate) fn text(val: Val) -> Typed {
        Typed::of(oid::TEXT, val)
    }

    pub(crate) fn null() -> Typed {
        Typed {
            val: Val::known(None),
            ty: None,
        }
    }

    pub(crate) fn any() -> Typed {
        Typed {
            val: Val::any(),
            ty: None,
        }
    }

    pub(crate) fn join(&self, other: &Typed) -> Typed {
        let null = |t: &Typed| t.ty.is_none() && t.val == Val::known(None);
        let ty = match (self.ty, other.ty) {
            (a, b) if a == b => a,
            (_, b) if null(self) => b,
            (a, _) if null(other) => a,
            _ => return Typed::any(),
        };
        Typed {
            val: self.val.join(&other.val),
            ty,
        }
    }

    /// What `RAISE` shows of it (`None`: NULL), when it is known.
    pub(crate) fn printed(&self, interp: &PgCatalog) -> Option<Option<String>> {
        match self.val.as_known()? {
            None => Some(None),
            Some(v) => Some(Some(eval::printed(interp, self.ty?, v)?)),
        }
    }

    /// It as a variable of type `target` holds it once assigned
    /// (exec_assign_value): converted, unknown where the analyzer can't.
    pub(crate) fn assigned_to(&self, target: Type, interp: &PgCatalog) -> Result<Val, Failure> {
        let (t, typmod) = target;
        let strings = [oid::TEXT, oid::VARCHAR].contains(&t);
        Ok(match (&self.val, self.ty) {
            (Val::OneOf(values), ty) => {
                let mut held = Vec::new();
                for value in values {
                    let source = match (ty, value) {
                        (Some(ty), _) => ty,
                        (None, None) => oid::TEXT,
                        (None, Some(_)) => return Ok(Val::any()),
                    };
                    match eval::assigned(source, value.as_deref(), t, typmod, interp) {
                        Outcome::Value(_, v) => held.push(Some(v)),
                        Outcome::Null => held.push(None),
                        Outcome::Error(e) if values.len() == 1 => return Err(e),
                        Outcome::Error(_) | Outcome::Unknown => return Ok(Val::any()),
                    }
                }
                Val::one_of(held.into_iter())
            }
            (Val::Text(_), Some(ty)) if strings && typmod.is_none() && is_string(ty) => {
                self.val.clone()
            }
            (Val::Array(_), _) if t == oid::TEXTARRAY && typmod.is_none() => self.val.clone(),
            _ => Val::any(),
        })
    }
}

/// What an expression can read: the block's variables and records' fields,
/// and the catalog.
pub(crate) trait Scope {
    /// The value of variable `name`; `None` when no variable has that name.
    fn variable(&self, name: &str) -> Option<Typed>;
    /// The value of field `field` of record `record`; `None` when no
    /// record has that name.
    fn field(&self, record: &str, field: &str) -> Option<Typed>;
    /// The catalog names are resolved in.
    fn interp(&self) -> &PgCatalog;
    /// The catalog, when what it holds now is what the expression reads
    /// (a statement that certainly runs, not one that only may).
    fn catalog(&self) -> Option<&PgCatalog>;
}

/// Parse `expr` as a select-list expression.
fn parse_expression(expr: &str) -> Option<Node> {
    let parsed = typedpg_pg_query::parse(&format!("SELECT {expr}")).ok()?;
    let [raw] = parsed.tree.stmts.as_slice() else {
        return None;
    };
    let Some(Node::SelectStmt(select)) = raw.stmt.as_ref() else {
        return None;
    };
    scalar(select).cloned()
}

/// The expression `SELECT expr` gives, reading nothing.
fn scalar(select: &ast::SelectStmt) -> Option<&Node> {
    if !plain(select) || !select.from_clause.is_empty() || !select.values_lists.is_empty() {
        return None;
    }
    let [Some(Node::ResTarget(target))] = select.target_list.as_slice() else {
        return None;
    };
    target.val.as_ref()
}

/// Whether a `SELECT` is only its output columns, and what they read.
fn plain(s: &ast::SelectStmt) -> bool {
    s.where_clause.is_none()
        && s.group_clause.is_empty()
        && s.having_clause.is_none()
        && s.sort_clause.is_empty()
        && s.limit_count.is_none()
        && s.limit_offset.is_none()
        && s.with_clause.is_none()
        && s.distinct_clause.is_empty()
        && s.larg.is_none()
        && s.into_clause.is_none()
        && s.locking_clause.is_empty()
}

/// The value of PL/pgSQL expression `expr` (its SQL text), or the error
/// evaluating it raises.
pub(crate) fn eval(scope: &dyn Scope, expr: &str) -> Result<Typed, Failure> {
    match parse_expression(expr) {
        Some(node) => eval_node(scope, &node),
        None => Ok(Typed::any()),
    }
}

pub(crate) fn eval_node(scope: &dyn Scope, node: &Node) -> Result<Typed, Failure> {
    Ok(match evaluated(scope, node)? {
        Some(value) => value,
        None => partly_known(scope, node),
    })
}

/// What `node` gives, evaluated for each value what it reads may have: `None`
/// when one isn't known.
fn evaluated(scope: &dyn Scope, node: &Node) -> Result<Option<Typed>, Failure> {
    let mut reads = Reads {
        scope,
        types: Vec::new(),
        values: Vec::new(),
        simple: true,
    };
    let Some(node) = reads.replaced(node) else {
        return Ok(None);
    };
    // Every combination of what is read.
    let mut rows: Vec<Vec<Option<Fact>>> = vec![Vec::new()];
    for values in &reads.values {
        if rows.len() * values.len() > MAX_ALTERNATIVES {
            return Ok(None);
        }
        rows = rows
            .iter()
            .flat_map(|row| {
                values.iter().map(move |v| {
                    let mut row = row.clone();
                    row.push(v.clone());
                    row
                })
            })
            .collect();
    }
    let outcomes = eval::plpgsql(&node, &reads.types, &rows, reads.simple, scope.interp());
    let mut ty = None;
    let mut values = Vec::new();
    for outcome in outcomes {
        match outcome {
            Outcome::Value(t, v) => {
                ty = Some(t);
                values.push(Some(v));
            }
            Outcome::Null => values.push(None),
            Outcome::Error(e) if rows.len() == 1 => return Err(e),
            Outcome::Error(_) | Outcome::Unknown => return Ok(None),
        }
    }
    Ok(Some(Typed {
        val: Val::one_of(values.into_iter()),
        ty,
    }))
}

/// What an expression reads, each replaced by an [`eval::read`].
struct Reads<'a> {
    scope: &'a dyn Scope,
    types: Vec<Type>,
    /// The values each may have (`None`: one that isn't known).
    values: Vec<Vec<Option<Fact>>>,
    /// No sub-select: what exec_simple_check_plan takes.
    simple: bool,
}

impl Reads<'_> {
    /// `node` over what it reads. `None` when the type of something it reads
    /// isn't known, or it holds a query.
    fn replaced(&mut self, node: &Node) -> Option<Node> {
        // An operand of an AND, an OR or a NOT that can't be told is a
        // condition nobody knows.
        if let Node::BoolExpr(b) = node {
            let mut b = b.clone();
            for arg in b.args.iter_mut().flatten() {
                *arg = match self.replaced(arg) {
                    Some(arg) => arg,
                    None => self.read(oid::BOOL, vec![None]),
                };
            }
            return Some(Node::BoolExpr(b));
        }
        let mut node = node.clone();
        let mut known = true;
        node.rewrite(&mut |n| !matches!(n, Node::SubLink(_)), &mut |n| {
            if !known {
                return;
            }
            let read = match n {
                Node::ColumnRef(c) => {
                    let names: Option<Vec<&str>> =
                        c.fields.iter().map(|f| string_of(f.as_ref())).collect();
                    match names.as_deref() {
                        Some([name]) => self.scope.variable(name),
                        Some([record, field]) => self.scope.field(record, field),
                        _ => None,
                    }
                }
                Node::ParamRef(_) => None,
                Node::SubLink(link) => match self.sublink(link) {
                    Some(replaced) => {
                        self.simple = false;
                        *n = replaced;
                        return;
                    }
                    None => None,
                },
                Node::FuncCall(call) => {
                    // An aggregate, a window function or one that returns a
                    // set isn't simple either (exec_simple_check_plan).
                    let interp = self.scope.interp();
                    if call.over.is_some()
                        || crate::resolve::walk::is_aggregate_call(call, interp)
                        || crate::resolve::walk::is_srf_call(call, interp)
                    {
                        self.simple = false;
                    }
                    match self.call(call) {
                        Some(value) => Some(value),
                        None => return,
                    }
                }
                _ => return,
            };
            match read.and_then(|r| self.value(&r)) {
                Some(read) => *n = read,
                None => known = false,
            }
        });
        known.then_some(node)
    }

    fn read(&mut self, t: PgTypeOid, values: Vec<Option<Fact>>) -> Node {
        self.types.push((t, None));
        self.values.push(values);
        eval::read(self.types.len() - 1)
    }

    fn value(&mut self, value: &Typed) -> Option<Node> {
        let fact = |v: &Option<String>| Some(v.clone().map_or(Fact::Null, Fact::Value));
        Some(match (&value.val, value.ty) {
            (Val::OneOf(values), Some(t)) => self.read(t, values.iter().map(fact).collect()),
            (Val::OneOf(values), None) if values.iter().all(Option::is_none) => {
                self.read(oid::TEXT, vec![Some(Fact::Null)])
            }
            (_, Some(t)) => self.read(t, vec![None]),
            _ => return None,
        })
    }

    /// `(SELECT expr)`, or an `EXISTS` over a view of the catalog.
    fn sublink(&mut self, link: &ast::SubLink) -> Option<Node> {
        let Some(Node::SelectStmt(select)) = link.subselect.as_ref() else {
            return None;
        };
        match link.sub_link_type {
            ast::SubLinkType::ExistsSublink => {
                let exists = catalog_exists(self.scope, self.scope.catalog()?, select);
                Some(self.read(oid::BOOL, vec![exists.map(|e| Fact::Value(bool_text(e)))]))
            }
            ast::SubLinkType::ExprSublink => self.replaced(scalar(select)?),
            _ => None,
        }
    }

    /// The value the catalog, or a routine the migrations created, gives a
    /// call over what is already replaced. `None` for one [`eval`] evaluates.
    fn call(&self, call: &ast::FuncCall) -> Option<Typed> {
        if call.agg_star || call.agg_distinct || call.over.is_some() || call.func_variadic {
            return None;
        }
        let scope = self.scope;
        let name = function_name(&call.funcname);
        let args = || -> Vec<Typed> {
            call.args
                .iter()
                .map(|a| a.as_ref().map_or_else(Typed::any, |a| self.argument(a)))
                .collect()
        };
        let bool = |answer: Option<bool>| {
            Typed::of(
                oid::BOOL,
                answer.map_or_else(Val::any, |a| Val::known(Some(bool_text(a)))),
            )
        };
        let text = |v: &Typed| v.val.as_known().cloned().flatten();
        Some(match (name, call.args.len()) {
            (Some("current_setting"), 1 | 2) => Typed::text(current_setting(scope, &args())),
            (Some("current_schema"), 0) => Typed::of(
                oid::NAME,
                scope.catalog().map_or_else(Val::any, |interp| {
                    Val::known(super::util::creation_schema(interp).ok())
                }),
            ),
            (Some("to_regclass"), 1) => {
                let arg = &args()[0];
                Typed::of(
                    REGCLASS,
                    match (scope.catalog(), arg.val.as_known()) {
                        (_, Some(None)) => Val::known(None),
                        (Some(interp), Some(Some(name))) if !interp.roles.uncertain.catalog => {
                            regclass(interp, name)
                        }
                        _ => Val::any(),
                    },
                )
            }
            // Answered from the catalog (pgmq.create's `IF NOT
            // has_column_privilege('pg_monitor', …) THEN GRANT …`), which is
            // authoritative while nothing it reads is recorded uncertain.
            (
                Some("has_table_privilege" | "has_sequence_privilege" | "has_column_privilege"),
                3 | 4,
            ) => {
                let args: Option<Vec<String>> = args().iter().map(text).collect();
                bool(args.and_then(|args| {
                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                    privilege_answer(scope.catalog()?, name?, &args)
                }))
            }
            // A PL/pgSQL function the migrations created, run on a copy.
            _ => {
                let interp = scope.catalog()?;
                let proc = super::do_block::followable(interp, call)?;
                super::do_block::function_value(interp, &proc, &args())
            }
        })
    }

    /// The value of `node`, whose reads are already replaced.
    fn argument(&self, node: &Node) -> Typed {
        struct Replaced<'a, 'b>(&'a Reads<'b>);
        impl Scope for Replaced<'_, '_> {
            fn variable(&self, name: &str) -> Option<Typed> {
                let i = (0..self.0.types.len()).find(|i| {
                    matches!(eval::read(*i), Node::ColumnRef(c)
                        if c.fields.first().is_some_and(|f| string_of(f.as_ref()) == Some(name)))
                })?;
                let values: Option<Vec<Option<String>>> = self.0.values[i]
                    .iter()
                    .map(|v| match v {
                        Some(Fact::Value(v)) => Some(Some(v.clone())),
                        Some(Fact::Null) => Some(None),
                        None => None,
                    })
                    .collect();
                Some(Typed::of(
                    self.0.types[i].0,
                    values.map_or_else(Val::any, Val::OneOf),
                ))
            }
            fn field(&self, _: &str, _: &str) -> Option<Typed> {
                None
            }
            fn interp(&self) -> &PgCatalog {
                self.0.scope.interp()
            }
            fn catalog(&self) -> Option<&PgCatalog> {
                self.0.scope.catalog()
            }
        }
        eval_node(&Replaced(self), node).unwrap_or_else(|_| Typed::any())
    }
}

/// `pg_type.oid` of `regclass`.
const REGCLASS: PgTypeOid = PgTypeOid::from_raw(2205);

fn bool_text(value: bool) -> String {
    if value { "t" } else { "f" }.to_owned()
}

/// `current_setting` of the search path, or of a custom setting.
fn current_setting(scope: &dyn Scope, args: &[Typed]) -> Val {
    let (Some(interp), [name, missing_ok @ ..]) = (scope.catalog(), args) else {
        return Val::any();
    };
    let Some(Some(name)) = name.val.as_known() else {
        return Val::any();
    };
    if name == "search_path" {
        return Val::known(Some(interp.search_path_guc.effective_setting()));
    }
    let uncertain = &interp.roles.uncertain;
    if !super::session::CustomSettings::is_custom(name) || uncertain.settings || uncertain.catalog {
        return Val::any();
    }
    match interp.custom_settings.get(name) {
        Some(value) => Val::known(Some(value.to_owned())),
        // One the session never set is NULL with `missing_ok` (an error
        // without, which isn't followed).
        None => match missing_ok.first().map(|m| m.val.as_known()) {
            Some(Some(Some(m))) if m == "t" => Val::known(None),
            _ => Val::any(),
        },
    }
}

fn string_of(node: Option<&Node>) -> Option<&str> {
    match node? {
        Node::String(s) => Some(s.sval.as_str()),
        _ => None,
    }
}

/// A function's name, unqualified, when it is unqualified or in
/// `pg_catalog`.
fn function_name(names: &[Option<Node>]) -> Option<&str> {
    match names {
        [name] => string_of(name.as_ref()),
        [schema, name] if string_of(schema.as_ref()) == Some("pg_catalog") => {
            string_of(name.as_ref())
        }
        _ => None,
    }
}

// ─── Strings with unknown parts ─────────────────────────────────────────────

/// A string `node` gives some part of which isn't known: what is known of it.
fn partly_known(scope: &dyn Scope, node: &Node) -> Typed {
    let string = |val: Val| Typed::text(val);
    match node {
        Node::ColumnRef(c) => {
            let names: Vec<Option<&str>> = c.fields.iter().map(|f| string_of(f.as_ref())).collect();
            match names.as_slice() {
                [Some(name)] => scope.variable(name),
                [Some(record), Some(field)] => scope.field(record, field),
                _ => None,
            }
            .unwrap_or_else(Typed::any)
        }
        Node::TypeCast(cast) => match (cast.arg.as_ref(), cast.type_name.as_deref()) {
            (Some(arg), Some(t)) => {
                let t = super::util::resolve_type_name(t, scope.interp())
                    .filter(|_| t.typmods.is_empty());
                match t {
                    Some(t) if [oid::TEXT, oid::VARCHAR].contains(&t) => {
                        Typed::of(t, text_of(scope, arg))
                    }
                    Some(oid::TEXTARRAY) => match partly_known(scope, arg) {
                        array @ Typed {
                            val: Val::Array(_), ..
                        } => array,
                        _ => Typed::of(oid::TEXTARRAY, Val::any()),
                    },
                    Some(t) => Typed::of(t, Val::any()),
                    None => Typed::any(),
                }
            }
            _ => Typed::any(),
        },
        Node::AArrayExpr(array) => {
            let elements: Option<Vec<Val>> = array
                .elements
                .iter()
                .map(|e| {
                    let e = eval_node(scope, e.as_ref()?).ok()?;
                    let null = e.val == Val::known(None);
                    (null || e.ty.is_none_or(is_string)).then_some(e.val)
                })
                .collect();
            match elements {
                Some(elements) => Typed::of(oid::TEXTARRAY, Val::Array(elements)),
                None => Typed::any(),
            }
        }
        Node::AExpr(e)
            if e.kind == ast::AExprKind::AexprOp && function_name(&e.name) == Some("||") =>
        {
            let (Some(left), Some(right)) = (e.lexpr.as_ref(), e.rexpr.as_ref()) else {
                return Typed::any();
            };
            if let Some(joined) = joined_arrays(scope, left, right) {
                return Typed::of(oid::TEXTARRAY, Val::Array(joined));
            }
            let (left, right) = (text_of(scope, left), text_of(scope, right));
            if [&left, &right].iter().any(|v| v.as_known() == Some(&None)) {
                return string(Val::known(None));
            }
            let mut pieces = left.pieces();
            pieces.extend(right.pieces());
            string(Val::from_pieces(pieces))
        }
        Node::CaseExpr(case) => {
            // One of the results, whichever branch is taken.
            let mut results: Vec<Option<&Node>> = Vec::new();
            for when in &case.args {
                let Some(Node::CaseWhen(w)) = when.as_ref() else {
                    return Typed::any();
                };
                results.push(w.result.as_ref());
            }
            results.push(case.defresult.as_ref());
            results
                .into_iter()
                .map(|r| match r {
                    Some(r) => eval_node(scope, r).unwrap_or_else(|_| Typed::any()),
                    None => Typed::null(),
                })
                .reduce(|a, b| a.join(&b))
                .unwrap_or_else(Typed::any)
        }
        Node::FuncCall(call) => partly_known_call(scope, call),
        _ => Typed::any(),
    }
}

/// `node` converted to `text`, as far as it is known.
fn text_of(scope: &dyn Scope, node: &Node) -> Val {
    let cast = Node::TypeCast(
        ast::TypeCast {
            arg: Some(node.clone()),
            type_name: Some(
                ast::TypeName {
                    type_oid: oid::TEXT.get(),
                    typemod: -1,
                    location: -1,
                    ..Default::default()
                }
                .into(),
            ),
            location: -1,
        }
        .into(),
    );
    match evaluated(scope, &cast) {
        Ok(Some(text)) => text.val,
        Err(_) => Val::any(),
        Ok(None) => {
            let value = partly_known(scope, node);
            match value.val {
                Val::Text(_) => value.val,
                Val::OneOf(_) if value.ty.is_some_and(is_string) => value.val,
                _ => Val::any(),
            }
        }
    }
}

/// `left || right` when either is an array of strings, some of which have
/// unknown parts.
fn joined_arrays(scope: &dyn Scope, left: &Node, right: &Node) -> Option<Vec<Val>> {
    let side = |node: &Node| {
        let value = eval_node(scope, node).ok()?;
        Some(match (value.val, value.ty) {
            (Val::Array(elements), _) => (true, elements),
            // (Whatever it holds, however many, is as unknown.)
            (Val::Text(_), Some(oid::TEXTARRAY)) => (true, vec![Val::any()]),
            (Val::OneOf(values), Some(oid::TEXTARRAY)) => {
                let [value] = values.as_slice() else {
                    return None;
                };
                let elements = match value {
                    None => Vec::new(),
                    Some(value) => {
                        let array = Array::read(scope.interp(), oid::TEXT, value)?;
                        if array.dimensions.len() > 1 {
                            return None;
                        }
                        array.items.into_iter().map(Val::known).collect()
                    }
                };
                (true, elements)
            }
            (val, t) if t.is_none_or(is_string) => (false, vec![val]),
            _ => return None,
        })
    };
    let ((l, mut elements), (r, more)) = (side(left)?, side(right)?);
    // (`array || NULL` joins a NULL array.)
    let null = |array: bool, e: &[Val]| !array && e == [Val::known(None)];
    if !(l || r) || null(l, &elements) || null(r, &more) {
        return None;
    }
    elements.extend(more);
    Some(elements)
}

fn partly_known_call(scope: &dyn Scope, call: &ast::FuncCall) -> Typed {
    if call.agg_star || call.agg_distinct || call.over.is_some() || call.func_variadic {
        return Typed::any();
    }
    let args: Vec<&Node> = call.args.iter().flatten().collect();
    let quoted = || Val::Text(vec![Piece::Hole(Hole::Quoted)]);
    match (function_name(&call.funcname), args.as_slice()) {
        (Some("pg_get_functiondef"), [_]) => {
            Typed::text(Val::Text(vec![Piece::Hole(Hole::FunctionDef)]))
        }
        // Whatever it holds, quoting makes it one name or one value.
        (Some("quote_ident" | "quote_literal" | "quote_nullable"), [_]) => Typed::text(quoted()),
        // Replacing text in a routine's definition still defines that
        // routine.
        (Some("replace"), [text, _, _]) => {
            let text = partly_known(scope, text);
            if text.val == Val::Text(vec![Piece::Hole(Hole::FunctionDef)]) {
                text
            } else {
                Typed::text(Val::any())
            }
        }
        (Some("format"), [format, rest @ ..]) => {
            let format = eval_node(scope, format).ok();
            match format.as_ref().and_then(|f| f.val.as_known()) {
                Some(Some(format)) => Typed::text(formatted(scope, format, rest)),
                _ => Typed::text(Val::any()),
            }
        }
        // What its body's RETURN gives.
        _ => {
            let reads = Reads {
                scope,
                types: Vec::new(),
                values: Vec::new(),
                simple: true,
            };
            scope
                .catalog()
                .and_then(|interp| {
                    let proc = super::do_block::followable(interp, call)?;
                    let args: Vec<Typed> = args
                        .iter()
                        .map(|a| eval_node(scope, a).unwrap_or_else(|_| Typed::any()))
                        .collect();
                    Some(super::do_block::function_value(interp, &proc, &args))
                })
                .or_else(|| reads.call(call))
                .unwrap_or_else(Typed::any)
        }
    }
}

/// `format(format, args...)` where not every argument is known: each
/// conversion (`%s`, `%2$I`, `%-10L`) on its own, by [`eval`] when its
/// argument is.
fn formatted(scope: &dyn Scope, format: &str, args: &[&Node]) -> Val {
    let mut pieces = Vec::new();
    let mut next = 0;
    let mut chars = format.chars().peekable();
    let mut literal = String::new();
    while let Some(c) = chars.next() {
        if c != '%' {
            literal.push(c);
            continue;
        }
        if chars.next_if_eq(&'%').is_some() {
            literal.push('%');
            continue;
        }
        let mut conversion = String::from("%");
        let mut digits = String::new();
        while let Some(d) = chars.next_if(char::is_ascii_digit) {
            digits.push(d);
        }
        // `n$`: the argument at position n; the next one follows it.
        if chars.next_if_eq(&'$').is_some() {
            match digits.parse::<usize>() {
                Ok(n) if n >= 1 => next = n - 1,
                _ => return Val::any(),
            }
        } else {
            conversion.push_str(&digits);
        }
        while let Some(c) = chars.next_if(|c| c.is_ascii_digit() || *c == '-') {
            conversion.push(c);
        }
        let (Some(kind @ ('s' | 'I' | 'L')), Some(arg)) = (chars.next(), args.get(next)) else {
            return Val::any();
        };
        let plain = conversion == "%";
        conversion.push(kind);
        next += 1;
        pieces.push(Piece::Lit(std::mem::take(&mut literal)));
        let one = Node::FuncCall(
            ast::FuncCall {
                funcname: ["pg_catalog", "format"]
                    .map(|name| Some(string_node(name)))
                    .to_vec(),
                args: vec![
                    Some(eval::literal(oid::TEXT, Some(&conversion))),
                    Some((*arg).clone()),
                ],
                location: -1,
                ..Default::default()
            }
            .into(),
        );
        match (evaluated(scope, &one), kind) {
            (Ok(Some(text)), _) => pieces.extend(text.val.pieces()),
            (Ok(None), 's') if plain => pieces.extend(text_of(scope, arg).pieces()),
            (Ok(None), 'I' | 'L') if plain => pieces.push(Piece::Hole(Hole::Quoted)),
            // (A NULL `%I` fails.)
            _ => return Val::any(),
        }
    }
    pieces.push(Piece::Lit(literal));
    Val::from_pieces(pieces)
}

fn string_node(text: &str) -> Node {
    Node::String(
        ast::String {
            sval: text.to_owned(),
        }
        .into(),
    )
}

// ─── What the catalog answers ───────────────────────────────────────────────

/// `to_regclass(text)` of a constant: the relation's name, or NULL when it
/// doesn't exist (a malformed name is an error, not followed).
fn regclass(interp: &PgCatalog, text: &str) -> Val {
    let Ok(name) = typedpg_core::QualifiedName::parse_in_schema(text, "") else {
        return Val::any();
    };
    let found = if name.schema.is_empty() {
        interp.resolve_table(None, &name.name).is_some()
            || interp.search_path.iter().any(|&ns| {
                interp
                    .pg_class
                    .values()
                    .any(|c| c.relnamespace == ns && c.relname == name.name)
            })
    } else {
        interp.namespace_oid(&name.schema).is_some_and(|ns| {
            interp
                .pg_class
                .values()
                .any(|c| c.relnamespace == ns && c.relname == name.name)
        })
    };
    if found {
        Val::known(Some(text.to_owned()))
    } else {
        Val::known(None)
    }
}

/// `function(role, object[, column], privilege)` over constants, answered from
/// the catalog: `None` when the role or object isn't known, the privilege
/// name isn't one (PG would error), or a recorded change may have altered what
/// the answer reads.
fn privilege_answer(interp: &PgCatalog, function: &str, args: &[&str]) -> Option<bool> {
    let (role, object, column, privilege) = match (function, args) {
        ("has_column_privilege", [r, o, c, p]) => (r, o, Some(c), p),
        ("has_table_privilege" | "has_sequence_privilege", [r, o, p]) => (r, o, None, p),
        _ => return None,
    };
    let uncertain = &interp.roles.uncertain;
    if uncertain.catalog
        || uncertain.privileges
        || uncertain.memberships
        || uncertain.roles
        || uncertain.owners
        || uncertain.default_acls
        || interp.roles.id(role).is_none()
    {
        return None;
    }
    let relid = relation_oid(interp, object)?;
    let privilege = match privilege.to_ascii_lowercase().as_str() {
        "select" => crate::ddl::acl::Privilege::Select,
        "insert" => crate::ddl::acl::Privilege::Insert,
        "update" => crate::ddl::acl::Privilege::Update,
        "delete" => crate::ddl::acl::Privilege::Delete,
        "truncate" => crate::ddl::acl::Privilege::Truncate,
        "references" => crate::ddl::acl::Privilege::References,
        "trigger" => crate::ddl::acl::Privilege::Trigger,
        "execute" => crate::ddl::acl::Privilege::Execute,
        "usage" => crate::ddl::acl::Privilege::Usage,
        "create" => crate::ddl::acl::Privilege::Create,
        "maintain" => crate::ddl::acl::Privilege::Maintain,
        _ => return None,
    };
    Some(match column {
        Some(column) => {
            let attributes = interp.attributes_of(relid);
            let attnum = attributes.iter().find(|a| a.attname == **column)?.attnum;
            interp.has_column_privilege(role, relid, attnum, privilege)
        }
        None if function == "has_sequence_privilege" => {
            interp.has_sequence_privilege(role, relid, privilege)
        }
        None => interp.has_table_privilege(role, relid, privilege),
    })
}

/// The relation `text` names (a qualified name, or an OID as text), when
/// the catalog holds it.
fn relation_oid(interp: &PgCatalog, text: &str) -> Option<crate::oid::PgClassOid> {
    if let Ok(oid) = text.trim().parse::<std::num::NonZeroU32>() {
        let oid = crate::oid::PgClassOid::from(oid);
        return interp.pg_class.get(&oid).map(|c| c.oid);
    }
    let name = typedpg_core::QualifiedName::parse_in_schema(text, "").ok()?;
    let class = if name.schema.is_empty() {
        interp.resolve_table(None, &name.name)
    } else {
        interp.resolve_table(Some(&name.schema), &name.name)
    };
    class.map(|c| c.oid)
}

// ─── Rows ───────────────────────────────────────────────────────────────────

/// What `FOREACH` assigns each iteration over a known array: its elements in
/// order, or its arrays of `slice` dimensions.
pub(crate) fn array_elements(scope: &dyn Scope, expr: &str, slice: i32) -> Option<Vec<Typed>> {
    let array = eval(scope, expr).ok()?;
    if let Val::Array(elements) = array.val {
        return (slice == 0).then(|| elements.into_iter().map(Typed::text).collect());
    }
    let interp = scope.interp();
    let t = array.ty?;
    let elem = interp.get_type(t)?.typelem?;
    if interp.array_type_of(elem) != Some(t) {
        return None;
    }
    let array = Array::read(interp, elem, array.val.as_known()?.as_deref()?)?;
    match usize::try_from(slice).ok()? {
        0 => Some(
            array
                .items
                .into_iter()
                .map(|e| Typed::of(elem, Val::known(e)))
                .collect(),
        ),
        slice => array
            .slices(slice)?
            .iter()
            .map(|a| Some(Typed::of(t, Val::known(Some(a.write(interp, t, elem)?)))))
            .collect(),
    }
}

/// The rows of a `SELECT * FROM (VALUES (...), ...) AS alias (columns)`
/// query of constants: each row's columns by name.
pub(crate) fn constant_values_rows(
    scope: &dyn Scope,
    query: &str,
) -> Option<Vec<Vec<(String, Typed)>>> {
    let parsed = typedpg_pg_query::parse(query).ok()?;
    let [raw] = parsed.tree.stmts.as_slice() else {
        return None;
    };
    let Some(Node::SelectStmt(select)) = raw.stmt.as_ref() else {
        return None;
    };
    // `SELECT *`.
    let [Some(Node::ResTarget(rt))] = select.target_list.as_slice() else {
        return None;
    };
    if !plain(select)
        || !matches!(rt.val.as_ref(), Some(Node::ColumnRef(star))
            if matches!(star.fields.as_slice(), [Some(Node::AStar(_))]))
    {
        return None;
    }
    let [Some(Node::RangeSubselect(sub))] = select.from_clause.as_slice() else {
        return None;
    };
    let Some(Node::SelectStmt(values)) = sub.subquery.as_ref() else {
        return None;
    };
    if values.values_lists.is_empty() || !plain(values) {
        return None;
    }
    let columns: Vec<String> = sub
        .alias
        .as_ref()?
        .colnames
        .iter()
        .map(|c| string_of(c.as_ref()).map(str::to_owned))
        .collect::<Option<_>>()?;
    let mut rows: Vec<Vec<(String, Typed)>> = Vec::new();
    for list in &values.values_lists {
        let Some(Node::List(list)) = list.as_ref() else {
            return None;
        };
        if list.items.len() != columns.len() {
            return None;
        }
        let mut row = Vec::new();
        for (column, item) in columns.iter().zip(&list.items) {
            let value = eval_node(scope, item.as_ref()?).ok()?;
            value.val.as_known()?;
            row.push((column.clone(), value));
        }
        rows.push(row);
    }
    // A column has one type: where its values have several, they are converted
    // to one, which isn't followed.
    for i in 0..columns.len() {
        let mut types = rows.iter().filter_map(|row| row[i].1.ty);
        let ty = types.next();
        if types.any(|t| Some(t) != ty) {
            return None;
        }
        rows.iter_mut().for_each(|row| row[i].1.ty = ty);
    }
    Some(rows)
}

/// The record a `FOR rec IN query` loop's iterations see, field by field,
/// whatever row they read: each output column's value as far as its
/// expression alone tells (a constant, a `CASE` of constants, a routine's
/// definition), unknown otherwise. `None` when the query isn't a plain
/// `SELECT` whose output columns are named.
pub(crate) fn query_record(scope: &dyn Scope, query: &str) -> Option<Vec<(String, Typed)>> {
    /// The query's rows, not the block's variables, are what its column
    /// references read.
    struct Rows<'a>(&'a dyn Scope);
    impl Scope for Rows<'_> {
        fn variable(&self, _: &str) -> Option<Typed> {
            None
        }
        fn field(&self, _: &str, _: &str) -> Option<Typed> {
            None
        }
        fn interp(&self) -> &PgCatalog {
            self.0.interp()
        }
        fn catalog(&self) -> Option<&PgCatalog> {
            self.0.catalog()
        }
    }
    let parsed = typedpg_pg_query::parse(query).ok()?;
    let [raw] = parsed.tree.stmts.as_slice() else {
        return None;
    };
    let Some(Node::SelectStmt(select)) = raw.stmt.as_ref() else {
        return None;
    };
    let mut fields = Vec::new();
    for target in &select.target_list {
        let Some(Node::ResTarget(rt)) = target.as_ref() else {
            return None;
        };
        let value = rt.val.as_ref()?;
        let name = if rt.name.is_empty() {
            match value {
                Node::ColumnRef(c) => string_of(c.fields.last()?.as_ref())?.to_owned(),
                Node::FuncCall(f) => string_of(f.funcname.last()?.as_ref())?.to_owned(),
                _ => return None,
            }
        } else {
            rt.name.clone()
        };
        let value = eval_node(&Rows(scope), value).unwrap_or_else(|_| Typed::any());
        fields.push((name, value));
    }
    Some(fields)
}

/// The truth of a condition — NULL isn't TRUE —, when the analyzer knows it.
pub(crate) fn truth(scope: &dyn Scope, expr: &str) -> Result<Option<bool>, Failure> {
    let value = eval(scope, expr)?;
    let value = value.assigned_to((oid::BOOL, None), scope.interp())?;
    Ok(value.as_known().map(|v| v.as_deref() == Some("t")))
}

/// `EXISTS (SELECT ... FROM view WHERE column = value AND ...)` over a
/// catalog view whose rows the analyzer's catalog holds: `pg_roles` /
/// `pg_authid` (`rolname`), `pg_user` (`usename`), `pg_extension`
/// (`extname`), `pg_publication`
/// (`pubname`, `puballtables`) and `pg_publication_tables` of a publication
/// that doesn't exist. `None` for anything else, or when what it reads may
/// differ from the catalog (see [`super::uncertain`]).
fn catalog_exists(scope: &dyn Scope, interp: &PgCatalog, select: &ast::SelectStmt) -> Option<bool> {
    let uncertain = &interp.roles.uncertain;
    if uncertain.catalog
        || !select.group_clause.is_empty()
        || select.having_clause.is_some()
        || select.with_clause.is_some()
        || select.limit_count.is_some()
        || select.limit_offset.is_some()
        || select.larg.is_some()
        || !select.values_lists.is_empty()
    {
        return None;
    }
    let [from] = select.from_clause.as_slice() else {
        return None;
    };
    let Some(Node::RangeVar(rv)) = from.as_ref() else {
        return None;
    };
    if !rv.catalogname.is_empty() || !matches!(rv.schemaname.as_str(), "" | "pg_catalog") {
        return None;
    }
    // An unqualified name is the catalog view only when the search path
    // finds it first: a user relation of that name earlier in the path
    // (`public, pg_catalog`), or a temporary one, is read instead — and a
    // temporary table created out of sight may be one.
    if rv.schemaname.is_empty()
        && (uncertain.temporary_tables.contains(&rv.relname)
            || interp
                .resolve_table(None, &rv.relname)
                .map(|c| c.relnamespace)
                != interp.namespace_oid("pg_catalog"))
    {
        return None;
    }
    let alias = rv.alias.as_ref().map(|a| a.aliasname.as_str());
    // The view's columns the WHERE pins: `column = value`, a bare boolean
    // column, `NOT column`.
    let mut equal: Vec<(String, String)> = Vec::new();
    let mut flags: Vec<(String, bool)> = Vec::new();
    let column = |node: &Node| -> Option<String> {
        let Node::ColumnRef(c) = node else {
            return None;
        };
        let names: Vec<&str> = c
            .fields
            .iter()
            .map(|f| string_of(f.as_ref()))
            .collect::<Option<_>>()?;
        match names.as_slice() {
            [name] => Some((*name).to_owned()),
            [qualifier, name] if Some(*qualifier) == alias || *qualifier == rv.relname => {
                Some((*name).to_owned())
            }
            _ => None,
        }
    };
    let mut conjuncts = Vec::new();
    if let Some(w) = select.where_clause.as_ref() {
        flatten_and(w, &mut conjuncts);
    }
    for conjunct in conjuncts {
        match conjunct {
            Node::AExpr(e)
                if e.kind == ast::AExprKind::AexprOp && function_name(&e.name) == Some("=") =>
            {
                let (l, r) = (e.lexpr.as_ref()?, e.rexpr.as_ref()?);
                let (col, value) = match (column(l), column(r)) {
                    (Some(c), None) => (c, r),
                    (None, Some(c)) => (c, l),
                    _ => return None,
                };
                let Some(Some(value)) = text_of(scope, value).as_known().cloned() else {
                    return None;
                };
                equal.push((col, value));
            }
            Node::BoolExpr(b) if b.boolop == ast::BoolExprType::NotExpr => {
                let [Some(arg)] = b.args.as_slice() else {
                    return None;
                };
                flags.push((column(arg)?, false));
            }
            other => flags.push((column(other)?, true)),
        }
    }
    let only = |allowed: &[&str]| {
        equal.iter().all(|(c, _)| allowed.contains(&c.as_str()))
            && flags.iter().all(|(c, _)| allowed.contains(&c.as_str()))
    };
    let value_of = |name: &str| -> Option<&str> {
        let mut values = equal
            .iter()
            .filter(|(c, _)| c == name)
            .map(|(_, v)| v.as_str());
        let first = values.next()?;
        // Two different values for one column match nothing; the caller
        // can't tell that from a missing one, so it isn't decided.
        values.all(|v| v == first).then_some(first)
    };
    match rv.relname.as_str() {
        "pg_roles" | "pg_authid" | "pg_user" => {
            let column = if rv.relname == "pg_user" {
                "usename"
            } else {
                "rolname"
            };
            if !flags.is_empty() || !only(&[column]) {
                return None;
            }
            let name = value_of(column)?;
            if uncertain.roles {
                return None;
            }
            Some(if rv.relname == "pg_user" {
                interp.roles.exists_with_login(name)
            } else {
                interp.roles.exists(name)
            })
        }
        "pg_extension" => {
            if !flags.is_empty() || !only(&["extname"]) {
                return None;
            }
            Some(interp.extension_by_name.contains_key(value_of("extname")?))
        }
        "pg_publication" => {
            if !only(&["pubname", "puballtables"]) {
                return None;
            }
            let name = value_of("pubname")?;
            let Some(all_tables) = super::publications::publication_all_tables(interp, name) else {
                return Some(false);
            };
            Some(
                flags
                    .iter()
                    .all(|(c, want)| c != "puballtables" || *want == all_tables),
            )
        }
        "pg_publication_tables" => {
            if !flags.is_empty() || !only(&["pubname", "schemaname", "tablename"]) {
                return None;
            }
            let name = value_of("pubname")?;
            if super::publications::publication_exists(interp, name) {
                return None;
            }
            Some(false)
        }
        _ => None,
    }
}

fn flatten_and<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
    match node {
        Node::BoolExpr(b) if b.boolop == ast::BoolExprType::AndExpr => {
            for arg in b.args.iter().flatten() {
                flatten_and(arg, out);
            }
        }
        other => out.push(other),
    }
}

// ─── What a statement may change ────────────────────────────────────────────

/// The prefix of the identifiers standing for a string's unknown parts.
const HOLE: &str = "typedpg_unknown_";

/// A name standing for a part of a computed string the analyzer doesn't
/// know, quoted by the code (see [`classify_dynamic`]): any name.
pub(crate) const UNKNOWN_PART: &str = HOLE;

/// Whether `name` holds a part of a computed string the analyzer doesn't
/// know, quoted by the code (`quote_ident(r.s || '_mv')`): it may be any
/// name.
pub(crate) fn is_unknown_part(name: &str) -> bool {
    name.contains(HOLE)
}

/// Who runs the statements [`classify_statement`] classifies: whether the
/// role is certainly a superuser (see [`acts_as_superuser`]), and the
/// catalog the routines they call, the triggers they fire, are found in
/// (see [`super::calls`]) — without one, a `CALL` may change anything and
/// a call is taken to change nothing.
#[derive(Clone, Copy)]
pub(crate) struct Runner<'a> {
    pub(crate) superuser: bool,
    pub(crate) catalog: Option<&'a PgCatalog>,
}

impl<'a> Runner<'a> {
    /// The role statements run as now, in `interp`.
    pub(crate) fn of(interp: &'a PgCatalog) -> Self {
        Runner {
            superuser: acts_as_superuser(interp),
            catalog: Some(interp),
        }
    }
}

/// What `EXECUTE` of string `val` may change: the string's statements, its
/// unknown parts the code quoted itself standing for one name each (every
/// alternative of a part that is one of a few texts), classified by
/// [`classify_sql`]. A string whose statements can't be told — a fully
/// unknown one, one with an unknown part pasted in unquoted (it may close
/// a literal or the statement and add any other: `' || r.n || '`) or a
/// quoted one that doesn't stand alone (see [`holes_stand_alone`]), one
/// that doesn't parse with its parts filled in — may change anything; a
/// routine's definition redefines that routine. `superuser`: whether the
/// role running it, and the catalog its calls are found in: see
/// [`Runner`].
pub(crate) fn classify_dynamic(val: &Val, runner: Runner<'_>, uncertain: &mut Uncertain) {
    let pieces = match val {
        Val::OneOf(values) => values
            .iter()
            .flatten()
            .map(|v| vec![Piece::Lit(v.clone())])
            .collect::<Vec<_>>(),
        Val::Text(pieces) => vec![pieces.clone()],
        // An array as a statement string: no text is kept of it.
        Val::Array(_) => vec![vec![Piece::Hole(Hole::Any)]],
    };
    for pieces in pieces {
        if pieces == [Piece::Hole(Hole::FunctionDef)] {
            uncertain.routines = true;
            continue;
        }
        // Expand the parts that are one of a few texts.
        let mut alternatives: Vec<String> = vec![String::new()];
        let mut holes = 0;
        for piece in &pieces {
            match piece {
                Piece::Lit(text) => alternatives.iter_mut().for_each(|a| a.push_str(text)),
                Piece::Hole(Hole::OneOf(texts))
                    if alternatives.len() * texts.len() <= MAX_ALTERNATIVES =>
                {
                    alternatives = alternatives
                        .iter()
                        .flat_map(|a| texts.iter().map(move |t| format!("{a}{t}")))
                        .collect();
                }
                // Raw text, or more alternatives than are followed.
                Piece::Hole(Hole::FunctionDef | Hole::Any | Hole::OneOf(_)) => {
                    uncertain.catalog = true;
                    return;
                }
                Piece::Hole(Hole::Quoted) => {
                    holes += 1;
                    alternatives
                        .iter_mut()
                        .for_each(|a| a.push_str(&format!(" {HOLE}{holes} ")));
                }
            }
        }
        for sql in alternatives {
            if holes > 0 && !holes_stand_alone(&sql) {
                uncertain.catalog = true;
                return;
            }
            classify_sql(&sql, runner, uncertain);
        }
    }
}

/// Whether every quoted unknown part of `sql` (see [`classify_dynamic`])
/// is a name of its own: a bare identifier token, not inside a literal,
/// a quoted name or a comment the code writes around it. Quoting makes the
/// part one token only where it stands alone: `quote_ident` leaves a `'`
/// as it is, so in `'(''' || quote_ident(r.n) || ''')'` it may close the
/// literal and run anything after it.
fn holes_stand_alone(sql: &str) -> bool {
    let Ok(scanned) = typedpg_pg_query::scan(sql) else {
        return false;
    };
    let bare = scanned
        .tokens
        .iter()
        .filter(|t| t.token == ast::Token::Ident)
        .filter_map(|t| sql.get(usize::try_from(t.start).ok()?..usize::try_from(t.end).ok()?))
        .filter(|text| {
            text.strip_prefix(HOLE)
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .count();
    bare == sql.matches(HOLE).count()
}

/// Whether the role statements run as now is certainly a superuser: a
/// `GRANT` it makes is recorded as made by the object's owner, and one of
/// a role membership as made by the bootstrap superuser
/// (`select_best_grantor`, `check_role_grantor`).
pub(crate) fn acts_as_superuser(interp: &PgCatalog) -> bool {
    let roles = &interp.roles;
    let uncertain = &roles.uncertain;
    if uncertain.catalog {
        return false;
    }
    let Some(name) = interp.session_identity.current_user() else {
        return true;
    };
    roles
        .id(name)
        .is_some_and(|id| roles.is_superuser(id) && !uncertain.roles)
}

/// What SQL `sql`, run by code the analyzer couldn't follow, may change
/// (`runner`: see [`Runner`]).
pub(crate) fn classify_sql(sql: &str, runner: Runner<'_>, uncertain: &mut Uncertain) {
    let Ok(parsed) = typedpg_pg_query::parse(sql) else {
        uncertain.catalog = true;
        return;
    };
    for raw in &parsed.tree.stmts {
        if let Some(stmt) = raw.stmt.as_ref() {
            classify_statement(stmt, runner, uncertain);
        }
    }
}

/// What statement `stmt`, run by code the analyzer couldn't follow, may
/// change (`runner`: see [`Runner`]): what it does itself, and what the
/// user code it runs does (see [`super::calls`]). The code is a function's
/// body: a statement PreventInTransactionBlock refuses there only fails,
/// and changes nothing.
pub(crate) fn classify_statement(stmt: &Node, runner: Runner<'_>, uncertain: &mut Uncertain) {
    if runner
        .catalog
        .is_some_and(|interp| super::txblock::forbidden_in_block(interp, stmt).is_some())
    {
        return;
    }
    classify_top_level_statement(stmt, runner, uncertain);
}

/// [`classify_statement`] of a migration's own statement, which runs at the
/// top level.
pub(crate) fn classify_top_level_statement(
    stmt: &Node,
    runner: Runner<'_>,
    uncertain: &mut Uncertain,
) {
    let superuser = runner.superuser;
    if let Some(interp) = runner.catalog {
        super::calls::statement_calls(interp, stmt, superuser, uncertain);
    }
    match stmt {
        // The procedure's body: what `calls` found it may do.
        Node::CallStmt(_) if runner.catalog.is_some() => {}
        // Rows, not the catalog.
        // A query changes rows, not the catalog — but for the settings a
        // `set_config` call changes (see `session::select_side_effects`).
        Node::SelectStmt(s) if s.into_clause.is_none() => {
            for (node, _) in stmt.nodes() {
                if let typedpg_pg_query::NodeRef::FuncCall(f) = node {
                    set_config_effects(f, uncertain);
                }
            }
        }
        Node::InsertStmt(_)
        | Node::UpdateStmt(_)
        | Node::DeleteStmt(_)
        | Node::MergeStmt(_)
        | Node::NotifyStmt(_)
        | Node::ListenStmt(_)
        | Node::UnlistenStmt(_)
        | Node::LockStmt(_)
        | Node::VacuumStmt(_)
        | Node::CheckPointStmt(_)
        | Node::TransactionStmt(_)
        | Node::ExplainStmt(_)
        | Node::CommentStmt(_)
        // Cursors: the session's, which a body's code already makes
        // uncertain (`cursors::note_user_code`).
        | Node::DeclareCursorStmt(_)
        | Node::ClosePortalStmt(_)
        | Node::FetchStmt(_) => {}
        Node::VariableSetStmt(s) if super::session::CustomSettings::is_custom(&s.name) => {
            uncertain.settings = true;
        }
        Node::VariableSetStmt(s)
            if !matches!(
                s.name.as_str(),
                "search_path" | "role" | "session_authorization"
            ) && !s.name.is_empty() => {}
        // Privileges are read by every role check afterwards.
        Node::GrantStmt(_) => uncertain.privileges = true,
        Node::GrantRoleStmt(_) => uncertain.memberships = true,
        Node::CreateRoleStmt(c) => {
            uncertain.roles = true;
            for option in &c.options {
                let Some(Node::DefElem(d)) = option.as_ref() else {
                    continue;
                };
                if matches!(d.defname.as_str(), "addroleto" | "rolemembers" | "adminmembers") {
                    uncertain.memberships = true;
                }
            }
        }
        Node::AlterRoleStmt(_) | Node::AlterRoleSetStmt(_) | Node::DropRoleStmt(_) => {
            uncertain.roles = true;
        }
        Node::RenameStmt(r) if r.rename_type == ast::ObjectType::ObjectRole => {
            uncertain.roles = true;
        }
        Node::AlterOwnerStmt(_) => uncertain.owners = true,
        Node::AlterTableStmt(a) if !a.cmds.is_empty() && a.cmds.iter().all(narrow_alter_table) => {
            for cmd in &a.cmds {
                let Some(Node::AlterTableCmd(c)) = cmd else {
                    continue;
                };
                match c.subtype {
                    ast::AlterTableType::AtChangeOwner => {
                        uncertain.owners = true;
                    }
                    // Which triggers fire (not the foreign keys' own: `ALL`
                    // turns those off, which nullability inference reads).
                    ast::AlterTableType::AtEnableTrig
                    | ast::AlterTableType::AtEnableAlwaysTrig
                    | ast::AlterTableType::AtEnableReplicaTrig
                    | ast::AlterTableType::AtDisableTrig
                    | ast::AlterTableType::AtEnableTrigUser
                    | ast::AlterTableType::AtDisableTrigUser => uncertain.triggers = true,
                    // Storage parameters: nothing the analyzer reads. (A
                    // constraint validated is: `convalidated` decides what
                    // later DDL accepts — structural.)
                    ast::AlterTableType::AtSetRelOptions
                    | ast::AlterTableType::AtResetRelOptions => {}
                    // Row-level security of the tables that exist.
                    _ => {
                        uncertain.row_security = true;
                    }
                }
            }
        }
        // Rows of existing tables: what a TRUNCATE's triggers do is found
        // as it is classified (see `calls`). When deferred constraints are
        // checked; a sequence's next value; a table or its indexes
        // rebuilt. (One that marks a clustering index changes what a later
        // CLUSTER does — structural.)
        Node::TruncateStmt(_) | Node::ConstraintsSetStmt(_) | Node::ReindexStmt(_) => {}
        Node::RepackStmt(r) if r.indexname.is_empty() => {}
        Node::AlterSeqStmt(a) if only_restarts(&a.options) => {}
        // A temporary table only the code may have created, dropped first:
        // the catalog has none of that name.
        Node::DropStmt(d) if drops_unknown_temporary_tables(runner, d) => {}
        // Whether a materialized view is populated.
        Node::RefreshMatViewStmt(_) => uncertain.matviews = true,
        // A temporary table dropped when its transaction ends: gone before
        // any later transaction; until then, a relation named without a
        // schema may be it (see `Uncertain::temporary_tables`).
        Node::CreateStmt(c) if dropped_on_commit(c.relation.as_deref(), c.oncommit) => {
            temporary_table(c.relation.as_deref(), uncertain);
        }
        Node::CreateTableAsStmt(c)
            if c.into.as_ref().is_some_and(|i| {
                dropped_on_commit(i.rel.as_deref(), i.on_commit)
            }) =>
        {
            temporary_table(c.into.as_ref().and_then(|i| i.rel.as_deref()), uncertain);
        }
        Node::AlterDefaultPrivilegesStmt(_) => {
            uncertain.default_acls = true;
        }
        _ => uncertain.catalog = true,
    }
}

/// What call `f` may change when it is a `set_config` the analyzer
/// doesn't follow (a non-constant one, one run per row): `role`,
/// `session_authorization` or `search_path` — or a setting it can't tell —
/// anything, as their `SET` would; a custom setting (`prefix.name`, read
/// through `current_setting` in a followed body), only the custom
/// settings; any other setting, nothing the analyzer reads.
pub(crate) fn set_config_effects(f: &ast::FuncCall, uncertain: &mut Uncertain) {
    if function_name(&f.funcname) != Some("set_config") {
        return;
    }
    let name = match f.args.first() {
        Some(Some(Node::AConst(c))) => match c.val.as_ref() {
            Some(ast::AConstValue::String(name)) => Some(name.sval.to_ascii_lowercase()),
            _ => None,
        },
        _ => None,
    };
    match name.as_deref() {
        Some("role" | "session_authorization" | "search_path") | None => uncertain.catalog = true,
        Some(n) if is_unknown_part(n) => uncertain.catalog = true,
        Some(n) if super::session::CustomSettings::is_custom(n) => uncertain.settings = true,
        Some(_) => {}
    }
}

/// A temporary table `relation` (dropped at commit) may exist in the
/// transaction: by name, or any name when only running the code tells.
fn temporary_table(relation: Option<&ast::RangeVar>, uncertain: &mut Uncertain) {
    match relation {
        Some(r) if !is_unknown_part(&r.relname) => uncertain.temporary_tables.add(&r.relname),
        _ => uncertain.temporary_tables.add_all(),
    }
}

/// Whether `ALTER SEQUENCE` options `options` only restart it.
fn only_restarts(options: &[Option<Node>]) -> bool {
    !options.is_empty()
        && options
            .iter()
            .all(|o| matches!(o, Some(Node::DefElem(d)) if d.defname == "restart"))
}

/// Whether `DROP TABLE IF EXISTS` statement `d` drops only temporary tables
/// (`pg_temp.` names) the catalog has none of: ones code the analyzer
/// couldn't follow may have created. One named without a schema may be a
/// lasting table.
fn drops_unknown_temporary_tables(runner: Runner<'_>, d: &ast::DropStmt) -> bool {
    let Some(interp) = runner.catalog else {
        return false;
    };
    d.missing_ok
        && d.remove_type == ast::ObjectType::ObjectTable
        && d.objects.iter().all(|o| match o {
            Some(Node::List(l)) => match l.items.as_slice() {
                [Some(Node::String(schema)), Some(Node::String(name))] => {
                    schema.sval == "pg_temp"
                        && if is_unknown_part(&name.sval) {
                            interp.temp_namespace.is_none()
                        } else {
                            interp.resolve_table(Some("pg_temp"), &name.sval).is_none()
                        }
                }
                _ => false,
            },
            _ => false,
        })
}

/// Whether a table `relation` created with `on_commit` is a temporary one
/// dropped when its transaction ends.
fn dropped_on_commit(relation: Option<&ast::RangeVar>, on_commit: ast::OnCommitAction) -> bool {
    relation.is_some_and(|r| r.relpersistence == "t")
        && on_commit == ast::OnCommitAction::OncommitDrop
}

/// Whether `ALTER TABLE` subcommand `cmd` has its own, narrow, uncertain
/// effect (see [`classify_statement`]): an owner change, a trigger
/// toggled, row-level security turned on, off or forced — or none the
/// analyzer reads (storage parameters).
fn narrow_alter_table(cmd: &Option<Node>) -> bool {
    matches!(cmd, Some(Node::AlterTableCmd(c)) if matches!(
        c.subtype,
        ast::AlterTableType::AtChangeOwner
            | ast::AlterTableType::AtEnableTrig
            | ast::AlterTableType::AtEnableAlwaysTrig
            | ast::AlterTableType::AtEnableReplicaTrig
            | ast::AlterTableType::AtDisableTrig
            | ast::AlterTableType::AtEnableTrigUser
            | ast::AlterTableType::AtDisableTrigUser
            | ast::AlterTableType::AtEnableRowSecurity
            | ast::AlterTableType::AtDisableRowSecurity
            | ast::AlterTableType::AtForceRowSecurity
            | ast::AlterTableType::AtNoForceRowSecurity
            | ast::AlterTableType::AtSetRelOptions
            | ast::AlterTableType::AtResetRelOptions
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A superuser, without a catalog.
    const BOOTSTRAP: Runner<'static> = Runner {
        superuser: true,
        catalog: None,
    };

    /// A scope with some variables and no record, whose catalog may have
    /// changed.
    struct Vars(Vec<(&'static str, Typed)>, PgCatalog);

    impl Vars {
        fn of(vars: Vec<(&'static str, Typed)>) -> Vars {
            Vars(vars, PgCatalog::new().unwrap())
        }
    }

    impl Scope for Vars {
        fn variable(&self, name: &str) -> Option<Typed> {
            self.0
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.clone())
        }

        fn field(&self, _: &str, _: &str) -> Option<Typed> {
            None
        }

        fn interp(&self) -> &PgCatalog {
            &self.1
        }

        fn catalog(&self) -> Option<&PgCatalog> {
            None
        }
    }

    fn val(scope: &Vars, expr: &str) -> Val {
        eval(scope, expr).unwrap().val
    }

    fn elements(scope: &Vars, expr: &str, slice: i32) -> Vec<Val> {
        let elements = array_elements(scope, expr, slice).unwrap();
        elements.into_iter().map(|e| e.val).collect()
    }

    fn text(s: &str) -> Val {
        Val::known(Some(s.to_owned()))
    }

    #[test]
    fn format_follows_positions_and_quoting() {
        let scope = Vars::of(vec![
            ("t", Typed::text(text("My Table"))),
            ("n", Typed::text(text("1"))),
        ]);
        assert_eq!(
            val(
                &scope,
                "format('UPDATE %1$I SET a = %2$L WHERE %1$I.b = %s', t, n)"
            ),
            text("UPDATE \"My Table\" SET a = '1' WHERE \"My Table\".b = 1")
        );
        assert_eq!(val(&scope, "format('%L', NULL)"), text("NULL"));
        assert_eq!(
            val(&scope, "quote_literal('it''s \\ here')"),
            text("E'it''s \\\\ here'")
        );
    }

    #[test]
    fn unknown_parts_stay_holes_between_known_text() {
        let scope = Vars::of(vec![]);
        // Quoted by the code: one name each.
        let one = val(&scope, "format('GRANT SELECT ON %I TO %I', o, 'app')");
        assert_eq!(
            one,
            Val::Text(vec![
                Piece::Lit("GRANT SELECT ON ".into()),
                Piece::Hole(Hole::Quoted),
                Piece::Lit(" TO app".into()),
            ])
        );
        let mut found = Uncertain::default();
        classify_dynamic(&one, BOOTSTRAP, &mut found);
        assert!(found.privileges, "{found:?}");
        assert!(!found.catalog);
        // Quoting a concatenation still makes it one name.
        assert_eq!(
            val(&scope, "quote_ident(s || '_mv')"),
            Val::Text(vec![Piece::Hole(Hole::Quoted)])
        );
        // Pasted in raw: the text may close the statement and run anything.
        let one = val(&scope, "format('GRANT %s ON %s TO %I', p, o, 'app')");
        assert_eq!(
            one,
            Val::Text(vec![
                Piece::Lit("GRANT ".into()),
                Piece::Hole(Hole::Any),
                Piece::Lit(" ON ".into()),
                Piece::Hole(Hole::Any),
                Piece::Lit(" TO app".into()),
            ])
        );
        let mut found = Uncertain::default();
        classify_dynamic(&one, BOOTSTRAP, &mut found);
        assert!(found.catalog, "{found:?}");
    }

    #[test]
    fn a_string_of_unknown_kind_may_change_anything() {
        let mut found = Uncertain::default();
        classify_dynamic(&Val::any(), BOOTSTRAP, &mut found);
        assert!(found.catalog);
    }

    #[test]
    fn a_case_of_constants_is_one_of_its_results() {
        let scope = Vars::of(vec![]);
        let one = val(
            &scope,
            "format('GRANT %I TO %I', CASE x WHEN 1 THEN 'a' ELSE 'b' END, m)",
        );
        let mut found = Uncertain::default();
        classify_dynamic(&one, BOOTSTRAP, &mut found);
        assert!(found.memberships, "{found:?}");
    }

    #[test]
    fn a_known_array_concatenates_slices_and_subscripts() {
        let array = |v: Option<&str>| Typed::of(oid::TEXTARRAY, Val::known(v.map(str::to_owned)));
        let scope = Vars::of(vec![
            ("t", array(Some("{a,b}"))),
            ("g", array(Some("{{a,x},{b,y}}"))),
            ("n", array(None)),
        ]);
        let texts = |t: &[&str]| t.iter().map(|t| text(t)).collect::<Vec<_>>();
        assert_eq!(
            elements(&scope, "t || ARRAY['c']", 0),
            texts(&["a", "b", "c"])
        );
        assert_eq!(elements(&scope, "g", 0), texts(&["a", "x", "b", "y"]));
        assert_eq!(elements(&scope, "g", 1), texts(&["{a,x}", "{b,y}"]));
        assert_eq!(elements(&scope, "g", 2), texts(&["{{a,x},{b,y}}"]));
        assert_eq!(elements(&scope, "g[:][1:1]", 0), texts(&["a", "b"]));
        assert_eq!(val(&scope, "t[2]"), text("b"));
        assert_eq!(val(&scope, "t[3]"), Val::known(None));
        assert_eq!(
            val(&scope, "(ARRAY[['a', 'x'], ['b', 'y']])[2][1]"),
            text("b")
        );
        assert_eq!(val(&scope, "'x' || t[1]"), text("xa"));
        // A variable that starts out NULL grows by `|| ARRAY[...]`.
        assert_eq!(elements(&scope, "n || ARRAY['a']", 0), texts(&["a"]));
        // The parts not known stay apart.
        assert_eq!(
            elements(&scope, "t || ARRAY['x_' || unknown]", 0)[..2],
            texts(&["a", "b"])
        );
    }
}
