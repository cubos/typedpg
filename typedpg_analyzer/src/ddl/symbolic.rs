//! The values a `DO` block's variables hold, as far as the analyzer can
//! know them without running the block, and what a statement it can't run
//! may change (see [`super::do_block`] and [`super::uncertain`]).
//!
//! A value is a set of possible constants — one when it is known — or a
//! string with unknown parts ([`Val`]): the literal pieces of a `format()`
//! or a concatenation around the parts the analyzer doesn't know. That is
//! enough to tell what an `EXECUTE format('GRANT %s ON %s TO %I', ...)`
//! can do — grant to the role the last argument names — without knowing
//! the privilege or the object. A known array constant (an `ARRAY[...]`
//! of known values, in a variable, concatenated with `||`, subscripted
//! or sliced) is kept element by element, so a loop over it is followed
//! iteration by iteration. No value is coerced to a type: a variable holds
//! a value only in its declared type's own form, and a comparison is
//! decided only when it doesn't depend on a coercion — anything else is
//! unknown, and the code around it uncertain. Nothing here evaluates a
//! query: a condition reading the catalog is decided only for the few
//! catalog views whose rows the analyzer's catalog holds directly (roles,
//! publications), when the name it reads is the view's.

use typedpg_pg_query::ast::{self, Node};

use super::uncertain::Uncertain;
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
    /// A known array constant, nested as PG nests it (`ARRAY[[...], [...]]`
    /// is an `Array` of `Array`s), lower bounds 1: what a loop over it
    /// (`FOREACH ... IN ARRAY v`), a subscript (`v[i]`, `v[l:u]`) or a
    /// concatenation (`v || ARRAY[...]`) is followed with. Its text form
    /// is not kept: an array used as a string is unknown here.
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
            Val::Array(_) => vec![Piece::Hole(Hole::Any)],
        }
    }

    /// The value quoted by `quote`, a quoting function (`quote_ident`,
    /// `quote_literal`, `quote_nullable`, `format`'s `%I` and `%L`): its
    /// quoted texts when they are known, else one quoted unknown part —
    /// whatever it holds, quoting makes it one name or one value.
    fn quoted(&self, quote: impl Fn(Option<&str>) -> Option<String>) -> Val {
        match self.map_text(quote) {
            Val::Text(pieces) if pieces == [Piece::Hole(Hole::Any)] => {
                Val::Text(vec![Piece::Hole(Hole::Quoted)])
            }
            known => known,
        }
    }

    /// The value with `f` applied to each possible text (an unknown part
    /// stays unknown): `lower`, and the quoting functions (see
    /// [`Val::quoted`]).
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
            Val::Array(_) => Val::any(),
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

/// A declared type, as far as the values it holds go: the few built-in
/// types whose values are kept and compared without coercion (see
/// [`VarType::hold`], [`truth`]); anything else is `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scalar {
    Int2,
    Int4,
    Int8,
    /// `text`, or an unconstrained `varchar`: a value is its own text.
    Text,
    /// `varchar(n)`: a text of at most `n` characters is held unchanged.
    Varchar(i32),
    /// `name`: a text shorter than `NAMEDATALEN` bytes is held unchanged.
    Name,
    Bool,
    Other,
}

/// A variable's declared type: a [`Scalar`] or an array of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VarType {
    pub(crate) scalar: Scalar,
    pub(crate) array: bool,
}

impl VarType {
    /// The type of OID `oid` (`pg_type.dat`), with modifier `typmod`.
    pub(crate) fn of(oid: u32, typmod: i32) -> VarType {
        let (scalar, array) = match oid {
            21 => (Scalar::Int2, false),
            23 => (Scalar::Int4, false),
            20 => (Scalar::Int8, false),
            25 => (Scalar::Text, false),
            1043 if typmod < 0 => (Scalar::Text, false),
            // VARHDRSZ.
            1043 => (Scalar::Varchar(typmod - 4), false),
            19 => (Scalar::Name, false),
            16 => (Scalar::Bool, false),
            1005 => (Scalar::Int2, true),
            1007 => (Scalar::Int4, true),
            1016 => (Scalar::Int8, true),
            1009 => (Scalar::Text, true),
            1015 if typmod < 0 => (Scalar::Text, true),
            1000 => (Scalar::Bool, true),
            _ => (Scalar::Other, false),
        };
        VarType { scalar, array }
    }

    /// `value` as a variable of this type holds it: unchanged when it is
    /// already in the type's own form (any text in a text variable, a
    /// canonical integer in range in an integer one, `t` / `f` in a
    /// boolean one, NULL in any), unknown when it would need a coercion —
    /// which the analyzer doesn't implement (`'01'` into an `int` is `1`).
    pub(crate) fn hold(self, value: Val) -> Val {
        fn scalar_ok(scalar: Scalar, text: &str) -> bool {
            let canonical = |min: i64, max: i64| {
                text.parse::<i64>()
                    .is_ok_and(|n| n.to_string() == text && (min..=max).contains(&n))
            };
            match scalar {
                Scalar::Text => true,
                Scalar::Int2 => canonical(i16::MIN.into(), i16::MAX.into()),
                Scalar::Int4 => canonical(i32::MIN.into(), i32::MAX.into()),
                Scalar::Int8 => canonical(i64::MIN, i64::MAX),
                Scalar::Varchar(n) => usize::try_from(n).is_ok_and(|n| text.chars().count() <= n),
                Scalar::Name => text.len() < 64,
                Scalar::Bool => matches!(text, "t" | "f"),
                Scalar::Other => false,
            }
        }
        fn ok(scalar: Scalar, array: bool, value: &Val) -> bool {
            match value {
                Val::OneOf(values) => values
                    .iter()
                    .all(|v| v.as_deref().is_none_or(|t| !array && scalar_ok(scalar, t))),
                Val::Text(_) => !array && scalar == Scalar::Text,
                // A nested array is a dimension of the same array.
                Val::Array(elements) => {
                    array
                        && elements
                            .iter()
                            .all(|e| ok(scalar, matches!(e, Val::Array(_)), e))
                }
            }
        }
        if (self.scalar == Scalar::Text && !self.array) || ok(self.scalar, self.array, &value) {
            value
        } else {
            Val::any()
        }
    }
}

/// What an expression can read: the block's variables and records' fields.
pub(crate) trait Scope {
    /// The value of variable `name`; `None` when no variable has that name.
    fn variable(&self, name: &str) -> Option<Val>;
    /// The declared type of variable `name`, when it is a scalar variable
    /// in scope.
    fn variable_type(&self, _name: &str) -> Option<VarType> {
        None
    }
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

/// An array type over a text type (`text[]`, `varchar[][]`): a known
/// array cast to it keeps its elements (their output text is the text
/// type's).
fn is_text_array_type(type_name: &ast::TypeName) -> bool {
    let names: Vec<&str> = type_name
        .names
        .iter()
        .filter_map(|n| string_of(n.as_ref()))
        .collect();
    let last = names.last().copied().unwrap_or_default();
    let elem = last.strip_prefix('_').unwrap_or(last);
    (!type_name.array_bounds.is_empty() || elem != last)
        && matches!(
            elem,
            "text" | "varchar" | "name" | "bpchar" | "char" | "character varying"
        )
        && type_name.typmods.is_empty()
}

/// The shape of a known array (its dimension lengths), when rectangular,
/// as PG requires; `[]` for a scalar, `None` for a ragged nest.
fn array_dims(value: &Val) -> Option<Vec<usize>> {
    let Val::Array(elems) = value else {
        return Some(Vec::new());
    };
    if elems.is_empty() {
        return Some(vec![0]);
    }
    let first = array_dims(&elems[0])?;
    if !elems.iter().all(|e| array_dims(e).as_ref() == Some(&first)) {
        return None;
    }
    let mut dims = vec![elems.len()];
    dims.extend(first);
    Some(dims)
}

/// `ARRAY[...]` of known values (`eval_node` on each element, nested
/// arrays included): a ragged constructor — one PG rejects at runtime —
/// is not followed.
fn array_value(scope: &dyn Scope, array: &ast::AArrayExpr) -> Val {
    let mut elems = Vec::with_capacity(array.elements.len());
    for e in &array.elements {
        let Some(e) = e.as_ref() else {
            return Val::any();
        };
        elems.push(eval_node(scope, e));
    }
    let nested = elems.iter().any(|v| matches!(v, Val::Array(_)));
    if nested
        && (elems.iter().any(|v| !matches!(v, Val::Array(_)))
            || elems
                .windows(2)
                .any(|w| array_dims(&w[0]) != array_dims(&w[1])))
    {
        return Val::any();
    }
    Val::Array(elems)
}

/// `left || right`: PG's `||` — text concatenation, or, when either side
/// is a known array, array concatenation (`array_cat`, `array_append`,
/// `array_prepend`). A NULL beside an array is a NULL array, the identity
/// (`v := v || ARRAY[...]` on a variable that starts out NULL); a NULL
/// beside text makes the text NULL.
fn concat_values(left: Val, right: Val) -> Val {
    if matches!(left, Val::Array(_)) || matches!(right, Val::Array(_)) {
        return array_concat(left, right);
    }
    if left.as_known() == Some(&None) || right.as_known() == Some(&None) {
        return Val::known(None);
    }
    let mut pieces = left.pieces();
    pieces.extend(right.pieces());
    Val::from_pieces(pieces)
}

fn array_concat(left: Val, right: Val) -> Val {
    match (left, right) {
        (Val::Array(mut a), Val::Array(b)) => {
            // `array_cat`: the same number of dimensions, the trailing
            // ones equal, appends along the first.
            let (dims_a, dims_b) = (
                array_dims(&Val::Array(a.clone())),
                array_dims(&Val::Array(b.clone())),
            );
            match (dims_a, dims_b) {
                (Some(da), Some(db)) if da.len() == db.len() && da[1..] == db[1..] => {
                    a.extend(b);
                    Val::Array(a)
                }
                _ => Val::any(),
            }
        }
        (Val::Array(a), scalar) => {
            if scalar.as_known() == Some(&None) {
                Val::Array(a)
            } else if array_dims(&Val::Array(a.clone())) == Some(vec![a.len()]) {
                let mut a = a;
                a.push(scalar);
                Val::Array(a)
            } else {
                Val::any()
            }
        }
        (scalar, Val::Array(mut b)) => {
            if scalar.as_known() == Some(&None) {
                Val::Array(b)
            } else if array_dims(&Val::Array(b.clone())) == Some(vec![b.len()]) {
                b.insert(0, scalar);
                Val::Array(b)
            } else {
                Val::any()
            }
        }
        _ => Val::any(),
    }
}

/// The subscripting of a known array (`arr[i]`, `arr[l:u]`,
/// `arr[:][1:1]`), as PG's `array_get_element` / `array_get_slice`
/// compute it with lower bounds 1: a plain subscripting that doesn't
/// name one element of every dimension, or names one outside, is a NULL
/// element; slices clamp to the array, an empty slice is `{}`. A slice
/// mixed with a plain subscript is not followed.
fn subscript_value(scope: &dyn Scope, ind: &ast::AIndirection) -> Val {
    fn flatten(ind: &ast::AIndirection) -> Option<(&Node, Vec<&ast::AIndices>)> {
        let arg = ind.arg.as_ref()?;
        let (base, mut items) = match arg {
            Node::AIndirection(inner) => flatten(inner)?,
            other => (other, Vec::new()),
        };
        for item in &ind.indirection {
            let Some(Node::AIndices(ai)) = item.as_ref() else {
                return None;
            };
            items.push(ai);
        }
        Some((base, items))
    }
    fn slice_ranges(value: &Val, ranges: &[(i64, i64)]) -> Option<Val> {
        if ranges.is_empty() {
            return Some(value.clone());
        }
        let Val::Array(elems) = value else {
            return None;
        };
        let (lo, hi) = ranges[0];
        let mut out = Vec::new();
        for i in lo..=hi {
            out.push(slice_ranges(elems.get((i - 1) as usize)?, &ranges[1..])?);
        }
        Some(Val::Array(out))
    }
    let Some((base_node, items)) = flatten(ind) else {
        return Val::any();
    };
    // One bound: `None` (outer) not followed, `None` (inner) omitted or
    // NULL — PG reads both as the array's own bound in a slice.
    let bound = |n: &Option<Node>| -> Option<Option<i64>> {
        match n {
            None => Some(None),
            Some(node) => match eval_node(scope, node).as_known() {
                Some(None) => Some(None),
                Some(Some(text)) => text.trim().parse::<i64>().ok().map(Some),
                None => None,
            },
        }
    };
    let subs = items
        .iter()
        .map(|item| Some((item.is_slice, bound(&item.lidx)?, bound(&item.uidx)?)))
        .collect::<Option<Vec<_>>>();
    let Some(subs) = subs else {
        return Val::any();
    };
    let base = eval_node(scope, base_node);
    if base.as_known() == Some(&None) {
        return Val::known(None);
    }
    if !matches!(base, Val::Array(_)) {
        return Val::any();
    }
    let Some(dims) = array_dims(&base) else {
        return Val::any();
    };
    if subs.iter().any(|(slice, ..)| *slice) {
        if subs.iter().any(|(slice, ..)| !*slice) || subs.len() > dims.len() {
            return Val::any();
        }
        let mut ranges: Vec<(i64, i64)> = Vec::new();
        for (d, &len) in dims.iter().enumerate() {
            let ub = len as i64;
            let (lo, hi) = match subs.get(d) {
                None => (1, ub),
                Some((_, lo, hi)) => (lo.unwrap_or(1), hi.unwrap_or(ub)),
            };
            let (lo, hi) = (lo.max(1), hi.min(ub));
            if lo > hi {
                return Val::Array(Vec::new());
            }
            ranges.push((lo, hi));
        }
        return slice_ranges(&base, &ranges).unwrap_or_else(Val::any);
    }
    if subs.len() != dims.len() {
        return Val::known(None);
    }
    let mut cur = base;
    // A plain subscript's index is `uidx` (`lidx` is its slice lower bound).
    for (_, _, hi) in subs {
        let Some(index) = hi else {
            return Val::known(None);
        };
        let Val::Array(elems) = &cur else {
            return Val::any();
        };
        let Some(picked) = index
            .checked_sub(1)
            .and_then(|p| usize::try_from(p).ok())
            .and_then(|p| elems.get(p))
        else {
            return Val::known(None);
        };
        cur = picked.clone();
    }
    cur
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
                Some(t) if is_text_array_type(t) => {
                    let value = eval_node(scope, arg);
                    if matches!(value, Val::Array(_)) {
                        value
                    } else {
                        Val::any()
                    }
                }
                // A typed NULL (`NULL::text[]`) is NULL, of that type.
                _ if matches!(arg, Node::AConst(c) if c.isnull) => Val::known(None),
                _ => Val::any(),
            }
        }
        Node::AArrayExpr(array) => array_value(scope, array),
        Node::AIndirection(ind) => subscript_value(scope, ind),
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
            concat_values(left, right)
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
        (Some("quote_ident"), [arg]) => arg.quoted(|v| v.map(typedpg_core::quote_identifier)),
        (Some("quote_literal"), [arg]) => arg.quoted(|v| v.map(quote_literal)),
        (Some("quote_nullable"), [arg]) => {
            arg.quoted(|v| Some(v.map_or_else(|| "NULL".to_owned(), quote_literal)))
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
        // Case mapping is the collation's: followed for ASCII only, any
        // other text's is unknown.
        (Some("lower"), [arg]) => {
            let ascii = match arg {
                Val::OneOf(values) => values.iter().flatten().all(|t| t.is_ascii()),
                Val::Text(pieces) => pieces.iter().all(|p| match p {
                    Piece::Lit(t) => t.is_ascii(),
                    Piece::Hole(Hole::OneOf(texts)) => texts.iter().all(|t| t.is_ascii()),
                    Piece::Hole(_) => true,
                }),
                Val::Array(_) => true,
            };
            if ascii {
                arg.map_text(|v| v.map(str::to_ascii_lowercase))
            } else {
                Val::any()
            }
        }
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
        // `has_table_privilege` / `has_sequence_privilege` /
        // `has_column_privilege` over constants, answered from the
        // catalog (pgmq.create's `IF NOT has_column_privilege('pg_monitor',
        // …) THEN GRANT …`): the catalog is authoritative while nothing
        // it reads is recorded uncertain.
        (Some("has_table_privilege"), [role, object, privilege]) => {
            privilege_answer(scope, Some(role), object, None, privilege, false)
        }
        (Some("has_sequence_privilege"), [role, object, privilege]) => {
            privilege_answer(scope, Some(role), object, None, privilege, true)
        }
        (Some("has_column_privilege"), [role, object, column, privilege]) => {
            privilege_answer(scope, Some(role), object, Some(column), privilege, false)
        }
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

/// `has_*_privilege(role, object[, column], privilege)` over constants,
/// answered from the catalog: `Val::any` when the catalog is absent, the
/// role or object isn't known, the privilege name isn't one (PG would
/// error), or a recorded change may have altered what the answer reads.
fn privilege_answer(
    scope: &dyn Scope,
    role: Option<&Val>,
    object: &Val,
    column: Option<&Val>,
    privilege: &Val,
    sequence: bool,
) -> Val {
    let text = |v: &Val| -> Option<String> { v.as_known().cloned().flatten() };
    let (Some(interp), Some(role), Some(object), Some(privilege_name)) = (
        scope.catalog(),
        role.and_then(text),
        text(object),
        text(privilege),
    ) else {
        return Val::any();
    };
    let uncertain = &interp.roles.uncertain;
    if uncertain.catalog
        || uncertain.privileges
        || uncertain.memberships
        || uncertain.roles
        || uncertain.owners
        || uncertain.default_acls
        || interp.roles.id(&role).is_none()
    {
        return Val::any();
    }
    let Some(relid) = relation_oid(interp, &object) else {
        return Val::any();
    };
    let privilege = match privilege_name.to_ascii_lowercase().as_str() {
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
        _ => return Val::any(),
    };
    let answer = match column {
        Some(column) => {
            let Some(column) = text(column) else {
                return Val::any();
            };
            let Some(attnum) = interp
                .attributes_of(relid)
                .iter()
                .find(|a| a.attname == column)
                .map(|a| a.attnum)
            else {
                return Val::any();
            };
            interp.has_column_privilege(&role, relid, attnum, privilege)
        }
        None if sequence => interp.has_sequence_privilege(&role, relid, privilege),
        None => interp.has_table_privilege(&role, relid, privilege),
    };
    Val::known(Some(if answer { "t" } else { "f" }.to_owned()))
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
            'I' => arg.quoted(|v| v.map(typedpg_core::quote_identifier)),
            'L' => arg.quoted(|v| Some(v.map_or_else(|| "NULL".to_owned(), quote_literal))),
            _ => return Val::any(),
        };
        pieces.extend(value.pieces());
    }
    pieces.push(Piece::Lit(literal));
    Val::from_pieces(pieces)
}

/// The elements of a known array expression (`ARRAY['a', 'b']`, a
/// variable holding one, a slice of one), flattened: what a `FOREACH`
/// without `SLICE` assigns each iteration.
pub(crate) fn array_elements(scope: &dyn Scope, expr: &str) -> Option<Vec<Val>> {
    fn flatten(value: Val, out: &mut Vec<Val>) {
        match value {
            Val::Array(elems) => {
                for e in elems {
                    flatten(e, out);
                }
            }
            other => out.push(other),
        }
    }
    let node = parse_expression(expr)?;
    let Val::Array(elems) = eval_node(scope, &node) else {
        return None;
    };
    let mut out = Vec::new();
    for e in elems {
        flatten(e, &mut out);
    }
    Some(out)
}

/// The slices of a known array along dimension `slice` (1-based), one
/// per position: what `FOREACH target SLICE n IN ARRAY expr` assigns
/// each iteration (the sliced dimension drops out, the rest keep their
/// order). `None` when the array or the dimension isn't known.
pub(crate) fn array_slices(scope: &dyn Scope, expr: &str, slice: i32) -> Option<Vec<Val>> {
    fn slice_at(value: &Val, dim: usize, pos: usize) -> Option<Val> {
        let Val::Array(elems) = value else {
            return None;
        };
        let picked = elems.get(pos)?;
        if dim == 0 {
            Some(picked.clone())
        } else {
            slice_at(picked, dim - 1, pos)
        }
    }
    if slice < 1 {
        return None;
    }
    let node = parse_expression(expr)?;
    let value = eval_node(scope, &node);
    let dims = array_dims(&value)?;
    let dim = (slice - 1) as usize;
    if dim >= dims.len() || !matches!(value, Val::Array(_)) {
        return None;
    }
    (0..dims[dim])
        .map(|pos| slice_at(&value, dim, pos))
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
            // A known array is a value, not NULL.
            let is_null = match &value {
                Val::Array(_) => false,
                _ => value.as_known()?.is_none(),
            };
            Some(match test.nulltesttype {
                ast::NullTestType::IsNull => is_null,
                ast::NullTestType::IsNotNull => !is_null,
            })
        }
        Node::AExpr(e) => {
            let op = function_name(&e.name)?;
            let (lexpr, rexpr) = (e.lexpr.as_ref()?, e.rexpr.as_ref()?);
            let left = eval_node(scope, lexpr);
            let right = eval_node(scope, rexpr);
            let (Some(left), Some(right)) = (left.as_known(), right.as_known()) else {
                return None;
            };
            let kinds = (operand(scope, lexpr), operand(scope, rexpr));
            // Both sides text: compared as text, by the collation —
            // equality only.
            let texts = matches!(
                kinds,
                (
                    Operand::Text | Operand::String,
                    Operand::Text | Operand::String
                )
            );
            // Ordered as integers only when both sides are: an integer
            // operand, or a string literal facing one (coerced to its
            // type). Text, `name`, a concatenation… order by their own
            // type (`'9' < '10'` is false as text).
            let integers = || -> Option<(i64, i64)> {
                if !matches!(
                    kinds,
                    (Operand::Integer, Operand::Integer | Operand::String)
                        | (Operand::String, Operand::Integer)
                ) {
                    return None;
                }
                // Only a literal already in the integer's own form: `' 2'`
                // or `'02'` is 2 only through the type's input function.
                let canonical =
                    |text: &str| text.parse::<i64>().ok().filter(|n| n.to_string() == text);
                Some((canonical(left.as_deref()?)?, canonical(right.as_deref()?)?))
            };
            // Whether two non-NULL values are equal, when that doesn't
            // depend on coercing one to the other's type (no coercion is
            // implemented): the same text is the same value; different
            // texts are different values when both are integers in
            // canonical form, or both are text.
            // Sides PG compares without a coercion the analyzer would have
            // to follow: two texts, two integers, or a string literal
            // facing a value (it takes that value's type). Two typed
            // values of different or unknown types (`int = text` has no
            // operator) are not decided.
            let comparable = matches!(
                kinds,
                (
                    Operand::Text | Operand::String,
                    Operand::Text | Operand::String
                ) | (Operand::Integer, Operand::Integer | Operand::String)
                    | (Operand::String, Operand::Integer | Operand::Other)
                    | (Operand::Other, Operand::String)
            );
            let equal = |l: &str, r: &str| -> Option<bool> {
                if !comparable {
                    return None;
                }
                let canonical = |t: &str| {
                    !t.is_empty()
                        && t.bytes().all(|b| b.is_ascii_digit())
                        && (t == "0" || !t.starts_with('0'))
                };
                if l == r {
                    Some(true)
                } else if texts
                    || (matches!(
                        kinds,
                        (Operand::Integer, Operand::Integer | Operand::String)
                            | (Operand::String, Operand::Integer)
                    ) && canonical(l)
                        && canonical(r))
                {
                    Some(false)
                } else {
                    None
                }
            };
            let distinct = || -> Option<bool> {
                if !comparable {
                    return None;
                }
                match (left, right) {
                    (Some(l), Some(r)) => equal(l, r).map(|eq| !eq),
                    _ => Some(left != right),
                }
            };
            match (e.kind, op) {
                (ast::AExprKind::AexprOp, "=") => equal(left.as_ref()?, right.as_ref()?),
                (ast::AExprKind::AexprOp, "<>" | "!=") => {
                    equal(left.as_ref()?, right.as_ref()?).map(|eq| !eq)
                }
                // Integers only: anything else compares by its type.
                (ast::AExprKind::AexprOp, "<") => integers().map(|(l, r)| l < r),
                (ast::AExprKind::AexprOp, "<=") => integers().map(|(l, r)| l <= r),
                (ast::AExprKind::AexprOp, ">") => integers().map(|(l, r)| l > r),
                (ast::AExprKind::AexprOp, ">=") => integers().map(|(l, r)| l >= r),
                (ast::AExprKind::AexprDistinct, _) => distinct(),
                (ast::AExprKind::AexprNotDistinct, _) => distinct().map(|d| !d),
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

/// What a comparison's operand is, as far as its type goes.
#[derive(Clone, Copy)]
enum Operand {
    /// Of a text type: a text or `varchar` variable, a text function's
    /// result.
    Text,
    /// Of an integer type: an integer constant or variable, a length.
    Integer,
    /// A string literal: of the other side's type (`unknown` until then).
    String,
    /// Anything else.
    Other,
}

/// The functions whose result is `text` (of those [`eval_call`] follows).
const TEXT_FUNCTIONS: &[&str] = &[
    "lower",
    "upper",
    "quote_ident",
    "quote_literal",
    "quote_nullable",
    "replace",
    "format",
    "concat",
    "concat_ws",
    "current_setting",
    "pg_get_functiondef",
];

fn operand(scope: &dyn Scope, node: &Node) -> Operand {
    match node {
        Node::AConst(c) => match c.val {
            Some(ast::AConstValue::String(_)) => Operand::String,
            Some(ast::AConstValue::Integer(_)) => Operand::Integer,
            _ => Operand::Other,
        },
        // `name` is not text here: it orders differently (by bytes).
        Node::ColumnRef(c) => match c.fields.as_slice() {
            [field] => match string_of(field.as_ref()).and_then(|n| scope.variable_type(n)) {
                Some(VarType {
                    scalar: Scalar::Text | Scalar::Varchar(_),
                    array: false,
                }) => Operand::Text,
                Some(VarType {
                    scalar: Scalar::Int2 | Scalar::Int4 | Scalar::Int8,
                    array: false,
                }) => Operand::Integer,
                _ => Operand::Other,
            },
            _ => Operand::Other,
        },
        // `text` or `varchar`: `name` and `char` compare differently.
        Node::TypeCast(cast)
            if cast.type_name.as_deref().is_some_and(|t| {
                is_text_type(t)
                    && matches!(
                        t.names.last().and_then(|n| string_of(n.as_ref())),
                        Some("text" | "varchar")
                    )
            }) =>
        {
            Operand::Text
        }
        Node::FuncCall(call)
            if function_name(&call.funcname).is_some_and(|f| TEXT_FUNCTIONS.contains(&f)) =>
        {
            Operand::Text
        }
        Node::FuncCall(call)
            if matches!(
                function_name(&call.funcname),
                Some("length" | "char_length" | "character_length")
            ) =>
        {
            Operand::Integer
        }
        _ => Operand::Other,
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
        // Quoted by the code: one name each.
        let val = eval(&scope, "format('GRANT SELECT ON %I TO %I', o, 'app')");
        assert_eq!(
            val,
            Val::Text(vec![
                Piece::Lit("GRANT SELECT ON ".into()),
                Piece::Hole(Hole::Quoted),
                Piece::Lit(" TO app".into()),
            ])
        );
        let mut found = Uncertain::default();
        classify_dynamic(&val, BOOTSTRAP, &mut found);
        assert!(found.privileges, "{found:?}");
        assert!(!found.catalog);
        // Quoting a concatenation still makes it one name.
        assert_eq!(
            eval(&scope, "quote_ident(s || '_mv')"),
            Val::Text(vec![Piece::Hole(Hole::Quoted)])
        );
        // Pasted in raw: the text may close the statement and run anything.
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
        let scope = Vars(vec![]);
        let val = eval(
            &scope,
            "format('GRANT %I TO %I', CASE x WHEN 1 THEN 'a' ELSE 'b' END, m)",
        );
        let mut found = Uncertain::default();
        classify_dynamic(&val, BOOTSTRAP, &mut found);
        assert!(found.memberships, "{found:?}");
    }

    #[test]
    fn a_known_array_concatenates_slices_and_subscripts() {
        let scope = Vars(vec![
            ("t", Val::Array(vec![text("a"), text("b")])),
            (
                "g",
                Val::Array(vec![
                    Val::Array(vec![text("a"), text("x")]),
                    Val::Array(vec![text("b"), text("y")]),
                ]),
            ),
        ]);
        assert_eq!(
            array_elements(&scope, "t || ARRAY['c']"),
            Some(vec![text("a"), text("b"), text("c")])
        );
        assert_eq!(
            array_elements(&scope, "ARRAY[['a', 'x'], ['b', 'y']]"),
            Some(vec![text("a"), text("x"), text("b"), text("y")])
        );
        assert_eq!(
            array_slices(&scope, "ARRAY[['a', 'x'], ['b', 'y']]", 1),
            Some(vec![
                Val::Array(vec![text("a"), text("x")]),
                Val::Array(vec![text("b"), text("y")]),
            ])
        );
        assert_eq!(eval(&scope, "t[2]"), text("b"));
        assert_eq!(eval(&scope, "t[3]"), Val::known(None));
        assert_eq!(
            eval(&scope, "(ARRAY[['a', 'x'], ['b', 'y']])[2][1]"),
            text("b")
        );
        assert_eq!(
            array_elements(&scope, "g[:][1:1]"),
            Some(vec![text("a"), text("b")])
        );
        // A scalar element joins a text concatenation as text.
        assert_eq!(eval(&scope, "'x' || t[1]"), text("xa"));
        // A variable that starts out NULL grows by `|| ARRAY[...]`.
        let scope = Vars(vec![("t", Val::known(None))]);
        assert_eq!(
            array_elements(&scope, "t || ARRAY['a']"),
            Some(vec![text("a")])
        );
    }
}
