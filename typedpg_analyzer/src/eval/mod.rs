//! The one evaluator of constant expressions: what PostgreSQL computes,
//! computed by PostgreSQL's own functions ([`typedpg_pg_query::eval`]).
//!
//! An expression is evaluated over its transformed tree
//! ([`crate::ddl::cooked`]): operators, routines and coercions resolved as
//! the parser resolves them. What it can't be certain of — a function that
//! isn't on the list ([`allowed`]), a value a setting or a locale changes, a
//! column whose value isn't known — is [`Outcome::Unknown`], and leaves the
//! rest of the expression standing. An [`Outcome::Error`] is an error every
//! execution raises, in PostgreSQL's words.

mod allowed;
mod collation;
mod fold;
mod session;
#[cfg(test)]
mod tests;

use typedpg_pg_query::ast;
use typedpg_pg_query::eval as pg;

pub(crate) use collation::Collation;
pub(crate) use fold::Folder;
pub(crate) use session::{Session, depends_on_settings};

/// Whether the folded condition `c` is TRUE.
pub(crate) fn is_true(c: &Cooked) -> bool {
    fold::as_bool(c) == Some(true)
}

use crate::ddl::cooked::{Cooked, Cooker};
use crate::error::{AnalyzeError, RawError, SourceSpan};
use crate::oid::PgTypeOid;
use crate::pg_catalog::{PgCatalog, oid};

/// What an expression evaluates to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// A value of a type, as its output function writes it — a date or time
    /// in the form that reads the same under every setting (ISO, UTC, an ISO
    /// 8601 interval).
    Value(PgTypeOid, String),
    Null,
    Error(Failure),
    /// Nothing certain.
    Unknown,
}

impl Outcome {
    pub(crate) fn error(self) -> Option<Failure> {
        match self {
            Outcome::Error(e) => Some(e),
            _ => None,
        }
    }

    /// The value, with its type.
    pub(crate) fn value(self) -> Option<(PgTypeOid, String)> {
        match self {
            Outcome::Value(t, v) => Some((t, v)),
            _ => None,
        }
    }
}

/// An error PostgreSQL raises evaluating an expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Failure {
    sqlstate: String,
    primary: String,
    detail: Option<String>,
}

impl Failure {
    pub(crate) fn new(e: pg::EvalError) -> Failure {
        Failure {
            sqlstate: e.sqlstate,
            primary: e.message,
            detail: e.detail.filter(|d| !d.is_empty()),
        }
    }

    /// The message and what its detail adds, which says which limit: `numeric
    /// field overflow: a field with precision 4, scale 2 must round to …`.
    pub(crate) fn message(&self) -> String {
        match self.detail.as_deref().map(|d| d.trim_end_matches('.')) {
            Some(detail) => {
                let (first, rest) =
                    detail.split_at(detail.chars().next().map_or(0, char::len_utf8));
                format!("{}: {}{rest}", self.primary, first.to_lowercase())
            }
            None => self.primary.clone(),
        }
    }

    /// The same of a literal's, whose message ends in its text: `malformed
    /// array literal: "{" (Unexpected end of input.)`.
    pub(crate) fn with_detail(&self) -> String {
        match &self.detail {
            Some(detail) => format!("{} ({detail})", self.primary),
            None => self.primary.clone(),
        }
    }

    fn kind(&self) -> AnalyzeError {
        let message = self.message();
        match self.sqlstate.as_str() {
            "22003" => AnalyzeError::NumericValueOutOfRange(message),
            "22012" => AnalyzeError::DivisionByZero(message),
            "0A000" => AnalyzeError::FeatureNotSupported(message),
            "22P02" => AnalyzeError::InvalidLiteral(message),
            _ => AnalyzeError::Evaluation {
                sqlstate: self.sqlstate.clone(),
                message,
            },
        }
    }

    /// The error, pointing at `span`.
    pub(crate) fn raw(&self, span: Option<SourceSpan>) -> RawError {
        RawError::new(self.kind(), span, None)
    }

    /// The error, pointing at `node`.
    pub(crate) fn at(&self, node: Option<&ast::Node>) -> AnalyzeError {
        self.raw(crate::error::expr_span(node)).finalize_implicit()
    }
}

/// What the evaluator is told of a part of an expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fact {
    /// Its value, of the part's own type, as an [`Outcome::Value`].
    Value(String),
    Null,
}

/// What is known of a part of an expression — a column, a parameter, a
/// variable, an aggregate. `None`: nothing more than what it is.
pub(crate) type Facts<'a> = dyn Fn(&ast::Node) -> Option<Fact> + 'a;

/// What the planner substitutes for a column reference before folding
/// (the output expression of a subquery it pulls up), if anything.
pub(crate) type Columns<'a> = dyn Fn(&ast::ColumnRef) -> Option<std::sync::Arc<ast::Node>> + 'a;

/// `text`, an untyped literal, read as a value of type `t` (its input
/// function) under the type modifier `typmod` by `session`.
pub(crate) fn input(session: &Session, t: PgTypeOid, typmod: Option<i32>, text: &str) -> Outcome {
    if !carries(t) {
        return Outcome::Unknown;
    }
    outcome(t, session.input(t, typmod, text))
}

/// Whether the literals of type `t` are read here: a built-in type's whose
/// input function needs nothing of the catalog.
pub(crate) fn carries(t: PgTypeOid) -> bool {
    allowed::carried(t)
}

/// What the output function of type `t` prints for `value` in `session`.
pub(crate) fn output(session: &Session, t: PgTypeOid, value: &str) -> Option<String> {
    match session.output(t, value) {
        pg::Outcome::Value(text) => Some(text),
        _ => None,
    }
}

/// The point in time of a `date` (in days), `timestamp` or `timestamptz` (in
/// microseconds) since 2000-01-01, an infinity being the extreme.
pub(crate) fn point(t: PgTypeOid, value: &str) -> Option<i128> {
    let extremes = match t {
        oid::DATE => (i64::from(i32::MIN), i64::from(i32::MAX)),
        oid::TIMESTAMP | oid::TIMESTAMPTZ => (i64::MIN, i64::MAX),
        _ => return None,
    };
    match pg::internal(t.get(), value)?.as_slice() {
        [p] if *p == extremes.0 => Some(i128::MIN),
        [p] if *p == extremes.1 => Some(i128::MAX),
        [p] => Some(i128::from(*p)),
        _ => None,
    }
}

/// An interval's months, days and microseconds; an infinity has the extremes
/// of the three.
pub(crate) fn interval(value: &str) -> Option<(i32, i32, i64)> {
    match pg::internal(oid::INTERVAL.get(), value)?.as_slice() {
        [months, days, time] => Some(((*months).try_into().ok()?, (*days).try_into().ok()?, *time)),
        _ => None,
    }
}

fn outcome(t: PgTypeOid, result: pg::Outcome) -> Outcome {
    match result {
        pg::Outcome::Value(v) => Outcome::Value(t, v),
        pg::Outcome::Null => Outcome::Null,
        pg::Outcome::Error(e) => Outcome::Error(Failure::new(e)),
        pg::Outcome::Unknown => Outcome::Unknown,
    }
}

/// What the planner folds `node` to, an expression that reads no column.
pub(crate) fn constant(node: Option<&ast::Node>, interp: &PgCatalog) -> Outcome {
    constant_in(node, interp, &|_| None)
}

/// [`constant`] of `node` in a scope whose columns `columns` substitutes:
/// `x::int2` over `(SELECT 40000 AS x) s` is `40000::int2` once `s` is
/// pulled up (`pullup_replace_vars` precedes `eval_const_expressions`).
pub(crate) fn constant_in(
    node: Option<&ast::Node>,
    interp: &PgCatalog,
    columns: &Columns<'_>,
) -> Outcome {
    evaluate(
        node,
        interp,
        columns,
        |cooker, node| Some(cooker.cook(node)),
        Folder::planning(interp),
    )
}

/// What the planner folds `node` to once converted to `target` (of type
/// modifier `typmod`) as an assignment converts it: a value written to a
/// column of that type, a LIMIT's conversion to `bigint`.
pub(crate) fn conversion(
    node: Option<&ast::Node>,
    target: PgTypeOid,
    typmod: Option<i32>,
    interp: &PgCatalog,
) -> Outcome {
    evaluate(
        node,
        interp,
        &|_| None,
        |cooker, node| Some(cooker.assigned(node, target, typmod)),
        Folder::planning(interp),
    )
}

/// What `node` gives executed by `session`, converted to `target` as
/// [`conversion`] does.
pub(crate) fn executed(
    node: &ast::Node,
    target: PgTypeOid,
    typmod: Option<i32>,
    interp: &PgCatalog,
    session: Session,
) -> Outcome {
    evaluate(
        Some(node),
        interp,
        &|_| None,
        |cooker, node| {
            Some(
                cooker
                    .in_session(session.clone())
                    .assigned(node, target, typmod),
            )
        },
        Folder::executing(interp).in_session(session.clone()),
    )
}

/// Nodes an expression may have to be evaluated: each enclosing operator is
/// evaluated again, so a long chain would cost its square.
const MAX_NODES: usize = 128;

/// Nodes a part of an expression over [`MAX_NODES`] may have: a chain of
/// thousands of operators has as many parts, each evaluated on its own.
const MAX_PART_NODES: usize = 8;

thread_local! {
    static NODE_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(MAX_NODES) };
}

/// While the operands of an operator the evaluator couldn't answer for are
/// evaluated one by one.
pub(crate) struct Parts(usize);

impl Parts {
    pub(crate) fn of(e: &ast::AExpr) -> Parts {
        let limit = NODE_LIMIT.get();
        if !fits(e, limit) {
            NODE_LIMIT.set(MAX_PART_NODES);
        }
        Parts(limit)
    }
}

impl Drop for Parts {
    fn drop(&mut self) {
        NODE_LIMIT.set(self.0);
    }
}

/// Whether `e` has fewer than `limit` nodes.
fn fits(e: &ast::AExpr, limit: usize) -> bool {
    [&e.lexpr, &e.rexpr]
        .into_iter()
        .flatten()
        .flat_map(ast::Node::nodes)
        .take(limit)
        .count()
        < limit
}

/// While an expression is being evaluated. Its types are inferred on the
/// way, and inference asks what the operators it meets fold to: only the
/// types matter there, and the answer would need the same inference again.
struct Running;

thread_local! {
    static RUNNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Running {
    /// `None` when already evaluating.
    fn enter() -> Option<Running> {
        (!RUNNING.replace(true)).then(|| Running)
    }
}

/// Whether an expression is being evaluated: nothing asked now of what an
/// expression folds to matters ([`Running`]).
pub(crate) fn running() -> bool {
    RUNNING.get()
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.set(false);
    }
}

fn evaluate(
    node: Option<&ast::Node>,
    interp: &PgCatalog,
    columns: &Columns<'_>,
    cook: impl FnOnce(&Cooker<'_>, &ast::Node) -> Option<Cooked>,
    folder: Folder<'_>,
) -> Outcome {
    let Some(node) = node else {
        return Outcome::Unknown;
    };
    let Some(reads_columns) = is_closed(node, columns) else {
        return Outcome::Unknown;
    };
    let substituted;
    let node = if reads_columns {
        substituted = substitute(node, columns);
        &substituted
    } else {
        node
    };
    let Some(_running) = Running::enter() else {
        return Outcome::Unknown;
    };
    let scope = crate::scope::Scope::default();
    let cooked = Cooker::over_scope(interp, &scope, node, &|_| None, |cooker| cook(cooker, node));
    match cooked.flatten() {
        Some(cooked) => folder.outcome(&cooked),
        None => Outcome::Unknown,
    }
}

/// Whether `node` reads nothing but constants and columns `columns`
/// substitutes (`Some`, true when there are such columns).
fn is_closed(node: &ast::Node, columns: &Columns<'_>) -> Option<bool> {
    use typedpg_pg_query::NodeRef;
    // The most common leaves, without a walk.
    if let ast::Node::ColumnRef(cr) = node {
        return columns(cr).is_some().then_some(true);
    }
    let mut reads_columns = false;
    let limit = NODE_LIMIT.get();
    for (i, (n, ..)) in node.nodes().enumerate() {
        match n {
            _ if i >= limit => return None,
            NodeRef::ColumnRef(cr) => {
                columns(cr)?;
                reads_columns = true;
            }
            NodeRef::ParamRef(_) | NodeRef::SubLink(_) | NodeRef::SetToDefault(_) => return None,
            _ => {}
        }
    }
    Some(reads_columns)
}

/// `node` with the columns `columns` knows replaced by their expressions: an
/// untyped literal as the `text` a subquery's output resolves it to.
fn substitute(node: &ast::Node, columns: &Columns<'_>) -> ast::Node {
    let mut node = node.clone();
    node.rewrite(&mut |_| true, &mut |n| {
        if let ast::Node::ColumnRef(cr) = n
            && let Some(value) = columns(cr)
        {
            *n = match &*value {
                literal @ ast::Node::AConst(c)
                    if c.isnull || matches!(c.val, Some(ast::AConstValue::String(_))) =>
                {
                    as_text(literal.clone())
                }
                value => value.clone(),
            };
        }
    });
    node
}

/// `literal::pg_catalog.text`.
fn as_text(literal: ast::Node) -> ast::Node {
    let name = |s: &str| Some(ast::Node::String(ast::String { sval: s.to_owned() }.into()));
    ast::Node::TypeCast(
        ast::TypeCast {
            arg: Some(literal),
            type_name: Some(
                ast::TypeName {
                    names: vec![name("pg_catalog"), name("text")],
                    typemod: -1,
                    location: -1,
                    ..Default::default()
                }
                .into(),
            ),
            location: -1,
        }
        .into(),
    )
}

/// `text` read as a boolean (boolin).
pub(crate) fn boolean(text: &str) -> Option<bool> {
    Some(input(&Session::UNKNOWN, oid::BOOL, None, text).value()?.1 == "t")
}

/// The type and value of a number as written (make_const): the first of
/// `integer`, `bigint` and `numeric` that holds it.
pub(crate) fn number(c: &ast::AConst) -> Option<(PgTypeOid, String)> {
    match c.val.as_ref()? {
        ast::AConstValue::Integer(i) => Some((oid::INT4, i.ival.to_string())),
        ast::AConstValue::Float(f) => [oid::INT4, oid::INT8, oid::NUMERIC]
            .into_iter()
            .find_map(|t| input(&Session::UNKNOWN, t, None, &f.fval).value()),
        _ => None,
    }
}

/// What the operator `e`, over constants, folds to.
pub(crate) fn operator(e: &ast::AExpr, interp: &PgCatalog) -> Outcome {
    if !fits(e, NODE_LIMIT.get()) {
        return Outcome::Unknown;
    }
    constant(Some(&ast::Node::AExpr(e.clone().into())), interp)
}

/// Whether a simple CASE's test equals a WHEN's value (`CASE test WHEN
/// when`): `test = when`, a NULL one counting as FALSE.
pub(crate) fn case_equal(
    test: Option<&ast::Node>,
    when: Option<&ast::Node>,
    interp: &PgCatalog,
) -> Option<bool> {
    let equal = ast::AExpr {
        name: vec![Some(ast::Node::String(
            ast::String {
                sval: "=".to_owned(),
            }
            .into(),
        ))],
        lexpr: Some(test?.clone()),
        rexpr: Some(when?.clone()),
        location: -1,
        ..Default::default()
    };
    match operator(&equal, interp) {
        Outcome::Value(_, v) => Some(v == "t"),
        Outcome::Null => Some(false),
        Outcome::Error(_) | Outcome::Unknown => None,
    }
}

/// The number an integer as written is (`42`, `0x1F`, `1_000`), if an `int8`
/// holds it.
pub(crate) fn read_integer(text: &str) -> Option<i128> {
    let (t, value) = input(&Session::UNKNOWN, oid::INT8, None, text).value()?;
    integer(t, &value)
}

/// What a value of a range type holds, as far as its simplification cares
/// (`range_contains_elem_support`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RangeShape {
    /// `empty`, or bounds that canonicalize to it (`(1,2)` of an integer
    /// range).
    Empty,
    /// No bound at all: `(,)`.
    Unbounded,
    /// Not empty, with at least one bound. (An `infinity` is a bound, only a
    /// missing one is infinite: `RangeBound.infinite`.)
    Bounded,
}

/// The shape of the literal `text` of the built-in range type `t`.
pub(crate) fn range_shape(interp: &PgCatalog, t: PgTypeOid, text: &str) -> Option<RangeShape> {
    let (_, value) = input(&Session::declared(interp), t, None, text).value()?;
    Some(match value.as_str() {
        "empty" => RangeShape::Empty,
        "(,)" => RangeShape::Unbounded,
        _ => RangeShape::Bounded,
    })
}

/// How two values of type `t` compare, by its default operator class (under
/// the C collation).
pub(crate) fn compare(t: PgTypeOid, a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let args = [(t.get(), Some(a)), (t.get(), Some(b))];
    match Session::UNKNOWN.call(pg::comparison(t.get())?, oid::INT4, &args) {
        pg::Outcome::Value(order) => Some(order.parse::<i32>().ok()?.cmp(&0)),
        _ => None,
    }
}

/// An integer value's number.
pub(crate) fn integer(t: PgTypeOid, value: &str) -> Option<i128> {
    [oid::INT2, oid::INT4, oid::INT8]
        .contains(&t)
        .then(|| value.parse().ok())?
}
