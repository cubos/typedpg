//! The values a `DO` block's variables hold, as far as the analyzer can
//! know them without running the block, and what a statement it can't run
//! may change (see [`super::do_block`] and [`super::uncertain`]).
//!
//! A value is a set of possible constants — one when it is known — or a
//! string with unknown parts ([`Val`]): the literal pieces of a `format()`
//! or a concatenation around the parts the analyzer doesn't know. That is
//! enough to tell what an `EXECUTE format('GRANT %s ON %s TO %I', ...)`
//! can do — grant to the role the last argument names — without knowing
//! the privilege or the object. Nothing here evaluates a query: a condition
//! reading the catalog is decided only for the few catalog views whose rows
//! the analyzer's catalog holds directly (roles, publications).

use typedpg_pg_query::ast::{self, Node};

use super::uncertain::{MaybeMemberships, MaybePrivileges, RoleScope, Uncertain};
use crate::pg_catalog::PgCatalog;

/// How many alternatives a value or an `EXECUTE`d string is followed with
/// before the analyzer treats it as unknown.
const MAX_ALTERNATIVES: usize = 64;

/// A value: one of a few constants (`None` is NULL), as their type's
/// output text — a single one when it is known — or a string with unknown
/// parts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Val {
    OneOf(Vec<Option<String>>),
    Text(Vec<Piece>),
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
    /// Anything.
    Any,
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
            (Val::OneOf(a), Val::OneOf(b)) => {
                let mut all = a.clone();
                for v in b {
                    if !all.contains(v) {
                        all.push(v.clone());
                    }
                }
                if all.len() > MAX_ALTERNATIVES {
                    Val::any()
                } else {
                    Val::OneOf(all)
                }
            }
            _ => Val::any(),
        }
    }

    /// The value as string pieces, NULL as the empty string (`format`'s
    /// `%s`, `concat`).
    fn pieces(&self) -> Vec<Piece> {
        match self {
            Val::OneOf(values) => {
                let texts: Vec<String> = values
                    .iter()
                    .map(|v| v.clone().unwrap_or_default())
                    .collect();
                one_of_piece(texts)
            }
            Val::Text(pieces) => pieces.clone(),
        }
    }

    /// The value with `f` applied to each possible text (an unknown part
    /// stays unknown): `quote_ident`, `quote_literal`.
    fn map_text(&self, f: impl Fn(Option<&str>) -> Option<String>) -> Val {
        match self {
            Val::OneOf(values) => Val::OneOf(values.iter().map(|v| f(v.as_deref())).collect()),
            Val::Text(pieces) => match pieces.as_slice() {
                [Piece::Lit(text)] => Val::known(f(Some(text))),
                [Piece::Hole(Hole::OneOf(texts))] => {
                    Val::OneOf(texts.iter().map(|t| f(Some(t))).collect())
                }
                _ => Val::any(),
            },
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
            _ => Val::Text(out),
        }
    }
}

fn one_of_piece(mut texts: Vec<String>) -> Vec<Piece> {
    texts.dedup();
    match texts.len() {
        1 => vec![Piece::Lit(texts.remove(0))],
        n if n > MAX_ALTERNATIVES => vec![Piece::Hole(Hole::Any)],
        _ => vec![Piece::Hole(Hole::OneOf(texts))],
    }
}

/// What an expression can read: the block's variables and records' fields.
pub(crate) trait Scope {
    /// The value of variable `name`; `None` when no variable has that name.
    fn variable(&self, name: &str) -> Option<Val>;
    /// The value of field `field` of record `record`; `None` when no
    /// record has that name.
    fn field(&self, record: &str, field: &str) -> Option<Val>;
    /// The catalog, when what it holds now is what the expression reads
    /// (a statement that certainly runs, not one that only may).
    fn catalog(&self) -> Option<&PgCatalog> {
        None
    }
}

/// `quote_literal` (quote.c): `'...'` with quotes doubled, `E'...'` with
/// backslashes doubled when there are any.
fn quote_literal(s: &str) -> String {
    let mut out = String::new();
    if s.contains('\\') {
        out.push('E');
    }
    out.push('\'');
    for c in s.chars() {
        if c == '\'' || c == '\\' {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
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
    if !select.from_clause.is_empty() || select.where_clause.is_some() {
        return None;
    }
    let [target] = select.target_list.as_slice() else {
        return None;
    };
    let Some(Node::ResTarget(rt)) = target.as_ref() else {
        return None;
    };
    rt.val.clone()
}

/// The value of PL/pgSQL expression `expr` (its SQL text).
pub(crate) fn eval(scope: &dyn Scope, expr: &str) -> Val {
    match parse_expression(expr) {
        Some(node) => eval_node(scope, &node),
        None => Val::any(),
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

/// The text types whose values the analyzer follows through a cast.
fn is_text_type(type_name: &ast::TypeName) -> bool {
    let names: Vec<&str> = type_name
        .names
        .iter()
        .filter_map(|n| string_of(n.as_ref()))
        .collect();
    let last = names.last().copied().unwrap_or_default();
    type_name.array_bounds.is_empty()
        && matches!(
            last,
            "text" | "varchar" | "name" | "bpchar" | "char" | "character varying"
        )
        && type_name.typmods.is_empty()
}

pub(crate) fn eval_node(scope: &dyn Scope, node: &Node) -> Val {
    match node {
        Node::AConst(c) => {
            if c.isnull {
                return Val::known(None);
            }
            Val::known(Some(match c.val.as_ref() {
                Some(ast::AConstValue::Integer(i)) => i.ival.to_string(),
                Some(ast::AConstValue::Float(f)) => f.fval.clone(),
                Some(ast::AConstValue::String(s)) => s.sval.clone(),
                Some(ast::AConstValue::Boolean(b)) => if b.boolval { "t" } else { "f" }.to_owned(),
                Some(ast::AConstValue::BitString(b)) => b.bsval.clone(),
                None => return Val::any(),
            }))
        }
        Node::ColumnRef(c) => {
            let names: Vec<Option<&str>> = c.fields.iter().map(|f| string_of(f.as_ref())).collect();
            match names.as_slice() {
                [Some(name)] => scope.variable(name).unwrap_or_else(Val::any),
                [Some(record), Some(field)] => scope.field(record, field).unwrap_or_else(Val::any),
                _ => Val::any(),
            }
        }
        Node::TypeCast(cast) => {
            let Some(arg) = cast.arg.as_ref() else {
                return Val::any();
            };
            match cast.type_name.as_deref() {
                Some(t) if is_text_type(t) => eval_node(scope, arg),
                _ => Val::any(),
            }
        }
        Node::AExpr(e)
            if e.kind == ast::AExprKind::AexprOp
                && function_name(&e.name) == Some("||")
                && e.lexpr.is_some() =>
        {
            let left = e
                .lexpr
                .as_ref()
                .map_or_else(Val::any, |l| eval_node(scope, l));
            let right = e
                .rexpr
                .as_ref()
                .map_or_else(Val::any, |r| eval_node(scope, r));
            // `NULL || x` is NULL.
            if left.as_known() == Some(&None) || right.as_known() == Some(&None) {
                return Val::known(None);
            }
            let mut pieces = left.pieces();
            pieces.extend(right.pieces());
            Val::from_pieces(pieces)
        }
        Node::CaseExpr(case) => {
            // One of the results, whichever branch is taken.
            let mut result: Option<Val> = None;
            let mut add = |v: Val| {
                result = Some(match result.take() {
                    Some(r) => r.join(&v),
                    None => v,
                });
            };
            for when in &case.args {
                let Some(Node::CaseWhen(w)) = when.as_ref() else {
                    return Val::any();
                };
                add(w
                    .result
                    .as_ref()
                    .map_or_else(Val::any, |r| eval_node(scope, r)));
            }
            add(case
                .defresult
                .as_ref()
                .map_or_else(|| Val::known(None), |d| eval_node(scope, d)));
            result.unwrap_or_else(Val::any)
        }
        Node::FuncCall(call) => eval_call(scope, call),
        _ => Val::any(),
    }
}

fn eval_call(scope: &dyn Scope, call: &ast::FuncCall) -> Val {
    if call.agg_star || call.agg_distinct || call.over.is_some() || call.func_variadic {
        return Val::any();
    }
    let args: Vec<Val> = call
        .args
        .iter()
        .map(|a| a.as_ref().map_or_else(Val::any, |a| eval_node(scope, a)))
        .collect();
    match (function_name(&call.funcname), args.as_slice()) {
        (Some("pg_get_functiondef"), [_]) => Val::Text(vec![Piece::Hole(Hole::FunctionDef)]),
        (Some("current_setting"), [name])
            if name.as_known() == Some(&Some("search_path".into())) =>
        {
            match scope.catalog() {
                Some(interp) => Val::known(Some(interp.search_path_guc.effective_setting())),
                None => Val::any(),
            }
        }
        // A custom setting the session never set is NULL with `missing_ok`
        // (an error without, which isn't followed).
        (Some("current_setting"), [name, rest @ ..])
            if rest.len() <= 1
                && matches!(name.as_known(), Some(Some(n))
                    if super::session::CustomSettings::is_custom(n)) =>
        {
            let (Some(interp), Some(Some(name))) = (scope.catalog(), name.as_known()) else {
                return Val::any();
            };
            let uncertain = &interp.roles.uncertain;
            if uncertain.settings || uncertain.catalog {
                return Val::any();
            }
            match interp.custom_settings.get(name) {
                Some(value) => Val::known(Some(value.to_owned())),
                None => match rest.first().map(Val::as_known) {
                    Some(Some(Some(missing_ok))) if missing_ok == "t" || missing_ok == "true" => {
                        Val::known(None)
                    }
                    _ => Val::any(),
                },
            }
        }
        (Some("current_schema"), []) => match scope.catalog() {
            Some(interp) => Val::known(super::util::creation_schema(interp).ok()),
            None => Val::any(),
        },
        (Some("quote_ident"), [arg]) => arg.map_text(|v| v.map(typedpg_core::quote_identifier)),
        (Some("quote_literal"), [arg]) => arg.map_text(|v| v.map(quote_literal)),
        (Some("quote_nullable"), [arg]) => {
            arg.map_text(|v| Some(v.map_or_else(|| "NULL".to_owned(), quote_literal)))
        }
        (Some("replace"), [text, from, to]) => {
            match (text.as_known(), from.as_known(), to.as_known()) {
                (Some(t), Some(f), Some(r)) => match (t, f, r) {
                    (Some(t), Some(f), Some(r)) if !f.is_empty() => {
                        Val::known(Some(t.replace(f.as_str(), r)))
                    }
                    (Some(t), Some(f), Some(_)) if f.is_empty() => Val::known(Some(t.clone())),
                    _ => Val::known(None),
                },
                // Replacing text in a routine's definition still defines
                // that routine.
                _ if *text == Val::Text(vec![Piece::Hole(Hole::FunctionDef)]) => text.clone(),
                _ => Val::any(),
            }
        }
        (Some("format"), [format, rest @ ..]) => match format.as_known() {
            Some(Some(format)) => eval_format(format, rest),
            Some(None) => Val::known(None),
            None => Val::any(),
        },
        // Case mapping is the collation's: followed for ASCII only.
        (Some("lower"), [arg]) => arg.map_text(|v| {
            v.map(|t| t.is_ascii().then(|| t.to_ascii_lowercase()))
                .unwrap_or(None)
        }),
        (Some("length" | "char_length" | "character_length"), [arg]) => match arg.as_known() {
            Some(Some(text)) => Val::known(Some(text.chars().count().to_string())),
            Some(None) => Val::known(None),
            None => Val::any(),
        },
        (Some("to_regclass"), [arg]) => match (scope.catalog(), arg.as_known()) {
            (Some(interp), Some(Some(text))) if !interp.roles.uncertain.catalog => {
                regclass(interp, text)
            }
            (_, Some(None)) => Val::known(None),
            _ => Val::any(),
        },
        // A PL/pgSQL function the migrations created, run on a copy.
        _ if function_name(&call.funcname).is_none() || scope.catalog().is_some() => scope
            .catalog()
            .and_then(|interp| super::do_block::function_value(interp, call, &args))
            .unwrap_or_else(Val::any),
        _ => Val::any(),
    }
}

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

/// `format(format, args...)` (varlena.c `text_format`): `%s`, `%I`, `%L`
/// and `%%`, with an argument position (`%2$I`). Widths and flags are not
/// followed.
fn eval_format(format: &str, args: &[Val]) -> Val {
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
        // `n$`: the argument at position n; the next one follows it.
        let mut digits = String::new();
        while let Some(d) = chars.next_if(char::is_ascii_digit) {
            digits.push(d);
        }
        if !digits.is_empty() {
            if chars.next_if_eq(&'$').is_none() {
                return Val::any();
            }
            match digits.parse::<usize>() {
                Ok(n) if n >= 1 => next = n - 1,
                _ => return Val::any(),
            }
        }
        let Some(spec) = chars.next() else {
            return Val::any();
        };
        let Some(arg) = args.get(next) else {
            return Val::any();
        };
        next += 1;
        pieces.push(Piece::Lit(std::mem::take(&mut literal)));
        let value = match spec {
            's' => arg.clone(),
            // A NULL `%I` fails; one that runs had a value.
            'I' => arg.map_text(|v| v.map(typedpg_core::quote_identifier)),
            'L' => arg.map_text(|v| Some(v.map_or_else(|| "NULL".to_owned(), quote_literal))),
            _ => return Val::any(),
        };
        pieces.extend(value.pieces());
    }
    pieces.push(Piece::Lit(literal));
    Val::from_pieces(pieces)
}

/// The elements of a constant array expression (`ARRAY['a', 'b']`), one
/// dimension.
pub(crate) fn array_elements(scope: &dyn Scope, expr: &str) -> Option<Vec<Val>> {
    let node = parse_expression(expr)?;
    let node = match &node {
        Node::TypeCast(cast) => cast.arg.clone()?,
        _ => node,
    };
    let Node::AArrayExpr(array) = &node else {
        return None;
    };
    array
        .elements
        .iter()
        .map(|e| {
            let e = e.as_ref()?;
            if matches!(e, Node::AArrayExpr(_)) {
                return None;
            }
            Some(eval_node(scope, e))
        })
        .collect()
}

/// The rows of a `SELECT * FROM (VALUES (...), ...) AS alias (columns)`
/// query of constants: each row's columns by name.
pub(crate) fn constant_values_rows(
    scope: &dyn Scope,
    query: &str,
) -> Option<Vec<Vec<(String, Val)>>> {
    let parsed = typedpg_pg_query::parse(query).ok()?;
    let [raw] = parsed.tree.stmts.as_slice() else {
        return None;
    };
    let Some(Node::SelectStmt(select)) = raw.stmt.as_ref() else {
        return None;
    };
    let plain = |s: &ast::SelectStmt| {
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
    };
    if !plain(select) {
        return None;
    }
    // `SELECT *`.
    let [target] = select.target_list.as_slice() else {
        return None;
    };
    let Some(Node::ResTarget(rt)) = target.as_ref() else {
        return None;
    };
    let Some(Node::ColumnRef(star)) = rt.val.as_ref() else {
        return None;
    };
    if !matches!(star.fields.as_slice(), [Some(Node::AStar(_))]) {
        return None;
    }
    let [from] = select.from_clause.as_slice() else {
        return None;
    };
    let Some(Node::RangeSubselect(sub)) = from.as_ref() else {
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
    let mut rows = Vec::new();
    for list in &values.values_lists {
        let Some(Node::List(list)) = list.as_ref() else {
            return None;
        };
        if list.items.len() != columns.len() {
            return None;
        }
        let mut row = Vec::new();
        for (column, item) in columns.iter().zip(&list.items) {
            let value = eval_node(scope, item.as_ref()?);
            value.as_known()?;
            row.push((column.clone(), value));
        }
        rows.push(row);
    }
    Some(rows)
}

/// The record a `FOR rec IN query` loop's iterations see, field by field,
/// whatever row they read: each output column's value as far as its
/// expression alone tells (a constant, a `CASE` of constants, a routine's
/// definition), unknown otherwise. `None` when the query isn't a plain
/// `SELECT` whose output columns are named.
pub(crate) fn query_record(scope: &dyn Scope, query: &str) -> Option<Vec<(String, Val)>> {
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
        // Column references read the query's rows, not the block's
        // variables: only expressions without any are followed.
        let reads_rows = value
            .nodes()
            .any(|(n, _)| matches!(n, typedpg_pg_query::NodeRef::ColumnRef(_)));
        let val = match value {
            Node::FuncCall(f) if function_name(&f.funcname) == Some("pg_get_functiondef") => {
                Val::Text(vec![Piece::Hole(Hole::FunctionDef)])
            }
            Node::CaseExpr(case) => {
                // The results alone, when they are constants.
                let mut result: Option<Val> = None;
                let mut ok = true;
                for when in &case.args {
                    match when.as_ref() {
                        Some(Node::CaseWhen(w)) => match w.result.as_ref() {
                            Some(r @ Node::AConst(_)) => {
                                let v = eval_node(scope, r);
                                result = Some(result.map_or(v.clone(), |acc| acc.join(&v)));
                            }
                            _ => ok = false,
                        },
                        _ => ok = false,
                    }
                }
                let default = match case.defresult.as_ref() {
                    None => Some(Val::known(None)),
                    Some(d @ Node::AConst(_)) => Some(eval_node(scope, d)),
                    Some(_) => None,
                };
                match (ok, default, result) {
                    (true, Some(d), Some(r)) => r.join(&d),
                    _ => Val::any(),
                }
            }
            _ if reads_rows => Val::any(),
            _ => eval_node(scope, value),
        };
        fields.push((name, val));
    }
    Some(fields)
}

// ─── Conditions ─────────────────────────────────────────────────────────────

/// The truth of a condition, when the analyzer knows it.
pub(crate) fn truth(scope: &dyn Scope, expr: &str) -> Option<bool> {
    let node = parse_expression(expr)?;
    truth_node(scope, &node)
}

fn truth_node(scope: &dyn Scope, node: &Node) -> Option<bool> {
    match node {
        Node::BoolExpr(b) => {
            let args: Vec<Option<bool>> = b
                .args
                .iter()
                .map(|a| a.as_ref().and_then(|a| truth_node(scope, a)))
                .collect();
            match b.boolop {
                ast::BoolExprType::NotExpr => match args.as_slice() {
                    [Some(v)] => Some(!v),
                    _ => None,
                },
                ast::BoolExprType::AndExpr => {
                    if args.contains(&Some(false)) {
                        Some(false)
                    } else if args.iter().all(|a| *a == Some(true)) {
                        Some(true)
                    } else {
                        None
                    }
                }
                ast::BoolExprType::OrExpr => {
                    if args.contains(&Some(true)) {
                        Some(true)
                    } else if args.iter().all(|a| *a == Some(false)) {
                        Some(false)
                    } else {
                        None
                    }
                }
            }
        }
        Node::SubLink(link) if link.sub_link_type == ast::SubLinkType::ExistsSublink => {
            let Some(Node::SelectStmt(select)) = link.subselect.as_ref() else {
                return None;
            };
            catalog_exists(scope, scope.catalog()?, select)
        }
        // `(SELECT condition)`: a scalar subquery of one condition, read
        // from nothing.
        Node::SubLink(link) if link.sub_link_type == ast::SubLinkType::ExprSublink => {
            let Some(Node::SelectStmt(select)) = link.subselect.as_ref() else {
                return None;
            };
            if !select.from_clause.is_empty()
                || select.where_clause.is_some()
                || select.larg.is_some()
                || !select.values_lists.is_empty()
                || select.with_clause.is_some()
                || select.limit_count.is_some()
                || select.limit_offset.is_some()
                || select.having_clause.is_some()
                || !select.group_clause.is_empty()
            {
                return None;
            }
            let [Some(Node::ResTarget(target))] = select.target_list.as_slice() else {
                return None;
            };
            truth_node(scope, target.val.as_ref()?)
        }
        Node::NullTest(test) => {
            let value = eval_node(scope, test.arg.as_ref()?);
            let is_null = value.as_known()?.is_none();
            Some(match test.nulltesttype {
                ast::NullTestType::IsNull => is_null,
                ast::NullTestType::IsNotNull => !is_null,
            })
        }
        Node::AExpr(e) => {
            let op = function_name(&e.name)?;
            let left = eval_node(scope, e.lexpr.as_ref()?);
            let right = eval_node(scope, e.rexpr.as_ref()?);
            let (Some(left), Some(right)) = (left.as_known(), right.as_known()) else {
                return None;
            };
            let integers = || -> Option<(i64, i64)> {
                Some((
                    left.as_deref()?.trim().parse().ok()?,
                    right.as_deref()?.trim().parse().ok()?,
                ))
            };
            match (e.kind, op) {
                (ast::AExprKind::AexprOp, "=") => Some(left.as_ref()? == right.as_ref()?),
                (ast::AExprKind::AexprOp, "<>" | "!=") => Some(left.as_ref()? != right.as_ref()?),
                // Integers only: anything else compares by its type.
                (ast::AExprKind::AexprOp, "<") => integers().map(|(l, r)| l < r),
                (ast::AExprKind::AexprOp, "<=") => integers().map(|(l, r)| l <= r),
                (ast::AExprKind::AexprOp, ">") => integers().map(|(l, r)| l > r),
                (ast::AExprKind::AexprOp, ">=") => integers().map(|(l, r)| l >= r),
                (ast::AExprKind::AexprDistinct, _) => Some(left != right),
                (ast::AExprKind::AexprNotDistinct, _) => Some(left == right),
                _ => None,
            }
        }
        _ => match eval_node(scope, node).as_known()?.as_deref()? {
            "t" | "true" => Some(true),
            "f" | "false" => Some(false),
            _ => None,
        },
    }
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
                let Some(Some(value)) = eval_node(scope, value).as_known().cloned() else {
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
            if uncertain.roles.contains(name) {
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
/// know (see [`classify_dynamic`]): any name.
pub(crate) const UNKNOWN_PART: &str = HOLE;

/// Whether `name` holds a part of a computed string the analyzer doesn't
/// know — the whole name, or a part of a quoted one (`"q_" || r.s`): it
/// may be any name.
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
/// unknown parts standing for one name each (every alternative of a part
/// that is one of a few texts), classified by [`classify_sql`]. A string
/// whose statements can't be told — a fully unknown one, one that doesn't
/// parse with its parts filled in — may change anything; a routine's
/// definition redefines that routine. `superuser`: whether the role
/// running it, and the catalog its calls are found in: see [`Runner`].
pub(crate) fn classify_dynamic(val: &Val, runner: Runner<'_>, uncertain: &mut Uncertain) {
    let pieces = match val {
        Val::OneOf(values) => values
            .iter()
            .flatten()
            .map(|v| vec![Piece::Lit(v.clone())])
            .collect::<Vec<_>>(),
        Val::Text(pieces) => vec![pieces.clone()],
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
                Piece::Hole(Hole::FunctionDef) => {
                    uncertain.catalog = true;
                    return;
                }
                Piece::Hole(_) => {
                    holes += 1;
                    alternatives
                        .iter_mut()
                        .for_each(|a| a.push_str(&format!(" {HOLE}{holes} ")));
                }
            }
        }
        for sql in alternatives {
            classify_sql(&sql, runner, uncertain);
        }
    }
}

/// The roles a role list names; a name standing for an unknown part, or
/// `PUBLIC`, `CURRENT_ROLE` and the like, is any role.
fn role_scope(specs: &[Option<Node>], scope: &mut RoleScope) {
    for spec in specs {
        match spec.as_ref() {
            Some(Node::RoleSpec(r)) => role_spec(r, scope),
            _ => scope.add_all(),
        }
    }
}

fn role_spec(spec: &ast::RoleSpec, scope: &mut RoleScope) {
    if spec.roletype == ast::RoleSpecType::RolespecCstring && !is_unknown_part(&spec.rolename) {
        scope.add(&spec.rolename);
    } else {
        scope.add_all();
    }
}

fn named(name: &str) -> RoleScope {
    let mut scope = RoleScope::default();
    if is_unknown_part(name) {
        scope.add_all();
    } else {
        scope.add(name);
    }
    scope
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
        .is_some_and(|id| roles.is_superuser(id) && !uncertain.roles.covers(roles.role_ref(id)))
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
/// user code it runs does (see [`super::calls`]).
pub(crate) fn classify_statement(stmt: &Node, runner: Runner<'_>, uncertain: &mut Uncertain) {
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
        Node::GrantStmt(g) => {
            let mut grantees = RoleScope::default();
            role_scope(&g.grantees, &mut grantees);
            if g.is_grant {
                // On the objects that exist: a GRANT creates none.
                let by_owner = superuser && g.grantor.is_none();
                let public = grantees.all;
                gain(uncertain, grantees, false, by_owner, public);
            } else if g.behavior == ast::DropBehavior::DropCascade {
                // A cascade takes what the grantees granted on, from anyone:
                // PUBLIC's grants too.
                lose(uncertain, RoleScope::every(), false, true);
            } else {
                let public = grantees.all;
                lose(uncertain, grantees, false, public);
            }
        }
        Node::GrantRoleStmt(g) => {
            let mut granted = RoleScope::default();
            for role in &g.granted_roles {
                match role.as_ref() {
                    Some(Node::AccessPriv(p)) => granted.merge(&named(&p.priv_name)),
                    _ => granted.add_all(),
                }
            }
            let mut members = RoleScope::default();
            role_scope(&g.grantee_roles, &mut members);
            if g.is_grant {
                let by_bootstrap = superuser && g.grantor.is_none();
                gain_memberships(uncertain, granted, members, by_bootstrap);
            } else if g.behavior == ast::DropBehavior::DropCascade {
                lose_memberships(uncertain, granted, RoleScope::every());
            } else {
                lose_memberships(uncertain, granted, members);
            }
        }
        Node::CreateRoleStmt(c) => {
            let role = named(&c.role);
            uncertain.roles.merge_scope(&role);
            uncertain.created_roles.merge(&role);
            for option in &c.options {
                let Some(Node::DefElem(d)) = option.as_ref() else {
                    continue;
                };
                let mut others = RoleScope::default();
                if let Some(Node::List(list)) = d.arg.as_ref() {
                    role_scope(&list.items, &mut others);
                } else {
                    others.add_all();
                }
                // A superuser's are recorded as the bootstrap superuser's
                // (`CreateRole`, like `check_role_grantor`).
                match d.defname.as_str() {
                    "addroleto" => gain_memberships(uncertain, others, role.clone(), superuser),
                    "rolemembers" | "adminmembers" => {
                        gain_memberships(uncertain, role.clone(), others, superuser);
                    }
                    _ => {}
                }
            }
        }
        Node::AlterRoleStmt(a) => {
            // An attribute may make the role a superuser, or take that:
            // what it may do reaches the objects created later too.
            let mut role = RoleScope::default();
            match a.role.as_deref() {
                Some(spec) => role_spec(spec, &mut role),
                None => role.add_all(),
            }
            uncertain.roles.merge_scope(&role);
            gain(uncertain, role.clone(), true, false, false);
            lose(uncertain, role, true, false);
        }
        Node::AlterRoleSetStmt(a) => {
            let mut role = RoleScope::default();
            match a.role.as_deref() {
                Some(spec) => role_spec(spec, &mut role),
                None => role.add_all(),
            }
            uncertain.roles.merge_scope(&role);
        }
        Node::DropRoleStmt(d) => {
            let mut roles = RoleScope::default();
            role_scope(&d.roles, &mut roles);
            uncertain.roles.merge_scope(&roles);
            lose(uncertain, roles.clone(), true, false);
            lose_memberships(uncertain, roles.clone(), RoleScope::every());
            lose_memberships(uncertain, RoleScope::every(), roles);
        }
        Node::RenameStmt(r) if r.rename_type == ast::ObjectType::ObjectRole => {
            // The role's grants follow it to its new name — its default
            // privileges too, which reach the objects created later.
            let mut roles = named(&r.subname);
            roles.merge(&named(&r.newname));
            uncertain.roles.merge_scope(&roles);
            // A role may now exist under the new name.
            uncertain.created_roles.merge(&named(&r.newname));
            gain(uncertain, roles.clone(), true, false, false);
            lose(uncertain, roles.clone(), true, false);
            gain_memberships(uncertain, roles.clone(), RoleScope::every(), false);
            gain_memberships(uncertain, RoleScope::every(), roles.clone(), false);
            lose_memberships(uncertain, roles.clone(), RoleScope::every());
            lose_memberships(uncertain, RoleScope::every(), roles);
        }
        Node::AlterOwnerStmt(a) => owner_change(a.newowner.as_deref(), uncertain),
        Node::AlterTableStmt(a) if !a.cmds.is_empty() && a.cmds.iter().all(narrow_alter_table) => {
            for cmd in &a.cmds {
                let Some(Node::AlterTableCmd(c)) = cmd else {
                    continue;
                };
                match c.subtype {
                    ast::AlterTableType::AtChangeOwner => {
                        owner_change(c.newowner.as_deref(), uncertain);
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
                        uncertain.row_security = Some(super::uncertain::Stamp::default());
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
        Node::AlterDefaultPrivilegesStmt(a) => {
            uncertain.default_acls = true;
            // The objects created later get these privileges, or lose them
            // — granted by their owners, who the defaults are for.
            let mut grantees = RoleScope::default();
            match a.action.as_deref() {
                Some(g) => role_scope(&g.grantees, &mut grantees),
                None => grantees.add_all(),
            }
            let public = grantees.all;
            gain(uncertain, grantees.clone(), true, true, public);
            lose(uncertain, grantees, true, public);
        }
        _ => uncertain.catalog = true,
    }
}

/// What call `f` may change when it is a `set_config` the analyzer
/// doesn't follow (a non-constant one, one run per row): `role`,
/// `session_authorization` or `search_path` — or a setting it can't tell —
/// anything, as their `SET` would; any other setting, only the settings.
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
        Some(_) => uncertain.settings = true,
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

/// `ALTER ... OWNER TO new_owner`: the new owner gains the object's
/// privileges, its old owner — unknown here — loses them. Only an object
/// that exists can change owners.
fn owner_change(new_owner: Option<&ast::RoleSpec>, uncertain: &mut Uncertain) {
    let mut owner = RoleScope::default();
    match new_owner {
        Some(spec) => role_spec(spec, &mut owner),
        None => owner.add_all(),
    }
    gain(uncertain, owner, false, false, false);
    lose(uncertain, RoleScope::every(), false, false);
    uncertain.owners.add_all();
}

/// `grantees` may have been granted privileges: on the objects that exist,
/// or on the ones created later too (`later_objects`); `by_owner`: see
/// [`MaybePrivileges::by_owner`]; `public`: see [`MaybePrivileges::public`]
/// (any grantee of a `GRANT` may be PUBLIC; an owner or a role an `ALTER
/// ROLE` names never is).
fn gain(
    uncertain: &mut Uncertain,
    grantees: RoleScope,
    later_objects: bool,
    by_owner: bool,
    public: bool,
) {
    if grantees.is_empty() {
        return;
    }
    let entry = MaybePrivileges {
        later_objects,
        by_owner,
        public,
        ..MaybePrivileges::new(grantees)
    };
    uncertain.merge(&Uncertain {
        gained_privileges: vec![entry],
        ..Uncertain::default()
    });
}

/// `grantees` may have lost privileges (see [`gain`]); `public`: whether
/// what PUBLIC holds may be lost — and so, once the loss may be rolled
/// back ([`Uncertain::make_symmetric`]), held again by every role, the
/// ones created later too.
fn lose(uncertain: &mut Uncertain, grantees: RoleScope, later_objects: bool, public: bool) {
    if grantees.is_empty() {
        return;
    }
    let entry = MaybePrivileges {
        later_objects,
        public,
        ..MaybePrivileges::new(grantees)
    };
    uncertain.merge(&Uncertain {
        lost_privileges: vec![entry],
        ..Uncertain::default()
    });
}

/// `members` may have been made members of `roles`; `by_bootstrap`: see
/// [`MaybeMemberships::by_bootstrap`].
fn gain_memberships(
    uncertain: &mut Uncertain,
    roles: RoleScope,
    members: RoleScope,
    by_bootstrap: bool,
) {
    if roles.is_empty() || members.is_empty() {
        return;
    }
    let entry = MaybeMemberships {
        by_bootstrap,
        ..MaybeMemberships::new(roles, members)
    };
    uncertain.merge(&Uncertain {
        gained_memberships: vec![entry],
        ..Uncertain::default()
    });
}

/// `members` may no longer be members of `roles`.
fn lose_memberships(uncertain: &mut Uncertain, roles: RoleScope, members: RoleScope) {
    if roles.is_empty() || members.is_empty() {
        return;
    }
    uncertain.merge(&Uncertain {
        lost_memberships: vec![MaybeMemberships::new(roles, members)],
        ..Uncertain::default()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A superuser, without a catalog.
    const BOOTSTRAP: Runner<'static> = Runner {
        superuser: true,
        catalog: None,
    };

    /// A scope with the variables `vars`, no record and no catalog.
    struct Vars(Vec<(&'static str, Val)>);

    impl Scope for Vars {
        fn variable(&self, name: &str) -> Option<Val> {
            self.0
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.clone())
        }

        fn field(&self, _: &str, _: &str) -> Option<Val> {
            None
        }
    }

    fn text(s: &str) -> Val {
        Val::known(Some(s.to_owned()))
    }

    #[test]
    fn format_follows_positions_and_quoting() {
        let scope = Vars(vec![("t", text("My Table")), ("n", text("1"))]);
        assert_eq!(
            eval(
                &scope,
                "format('UPDATE %1$I SET a = %2$L WHERE %1$I.b = %s', t, n)"
            ),
            text("UPDATE \"My Table\" SET a = '1' WHERE \"My Table\".b = 1")
        );
        assert_eq!(eval(&scope, "format('%L', NULL)"), text("NULL"));
        assert_eq!(
            eval(&scope, "quote_literal('it''s \\ here')"),
            text("E'it''s \\\\ here'")
        );
    }

    #[test]
    fn unknown_parts_stay_holes_between_known_text() {
        let scope = Vars(vec![]);
        let val = eval(&scope, "format('GRANT %s ON %s TO %I', p, o, 'app')");
        assert_eq!(
            val,
            Val::Text(vec![
                Piece::Lit("GRANT ".into()),
                Piece::Hole(Hole::Any),
                Piece::Lit(" ON ".into()),
                Piece::Hole(Hole::Any),
                Piece::Lit(" TO app".into()),
            ])
        );
        let mut found = Uncertain::default();
        classify_dynamic(&val, BOOTSTRAP, &mut found);
        let [granted] = found.gained_privileges.as_slice() else {
            panic!("one grant: {found:?}");
        };
        assert!(granted.grantees.contains("app"));
        assert!(!granted.grantees.contains("other"));
        // On the objects that exist, as their owners (a superuser ran it).
        assert!(!granted.later_objects);
        assert!(granted.by_owner);
        assert!(!found.catalog);
    }

    #[test]
    fn a_string_of_unknown_kind_may_change_anything() {
        let mut found = Uncertain::default();
        classify_dynamic(&Val::any(), BOOTSTRAP, &mut found);
        assert!(found.catalog);
    }

    #[test]
    fn a_case_of_constants_is_one_of_its_results() {
        let scope = Vars(vec![]);
        let val = eval(
            &scope,
            "format('GRANT %I TO %I', CASE x WHEN 1 THEN 'a' ELSE 'b' END, m)",
        );
        let mut found = Uncertain::default();
        classify_dynamic(&val, BOOTSTRAP, &mut found);
        let role = |id, name| super::super::uncertain::RoleRef {
            id: super::super::roles::RoleId(id),
            name,
            created: false,
        };
        let anyone = role(9, "anyone");
        assert!(found.membership_may_be_gained(role(1, "a"), anyone));
        assert!(found.membership_may_be_gained(role(2, "b"), anyone));
        assert!(!found.membership_may_be_gained(role(3, "c"), anyone));
    }
}
