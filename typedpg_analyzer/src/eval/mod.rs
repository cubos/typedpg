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
mod array;
mod collation;
mod condition;
mod fold;
mod plpgsql;
mod session;
#[cfg(test)]
mod tests;

use typedpg_pg_query::ast;
use typedpg_pg_query::eval as pg;

pub(crate) use array::Array;
pub(crate) use collation::Collation;
pub(crate) use condition::{
    Constants, Expression, folded_truth, over_row, over_scope, truth, truth_in_routine,
};
pub(crate) use fold::Folder;
pub(crate) use plpgsql::{assigned, plpgsql, printed, read};
pub(crate) use session::{Session, depends_on_settings};

/// Whether the folded condition `c` is TRUE.
pub(crate) fn is_true(c: &Cooked) -> bool {
    fold::as_bool(c) == Some(true)
}

use crate::ddl::cooked::{Cooked, Cooker};
use crate::error::{AnalyzeError, RawError, SourceSpan};
use crate::oid::{PgProcOid, PgTypeOid};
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

    /// exec_assign_value's, of the variable `name`.
    pub(crate) fn null_in_not_null_variable(name: &str) -> Failure {
        Failure {
            sqlstate: "22004".to_owned(),
            primary: format!(
                "null value cannot be assigned to variable \"{name}\" declared NOT NULL"
            ),
            detail: None,
        }
    }

    /// A feature PostgreSQL doesn't support, in its words.
    pub(crate) fn unsupported(message: String) -> Failure {
        Failure {
            sqlstate: "0A000".to_owned(),
            primary: message,
            detail: None,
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

/// [`constant`] of `node` in a scope whose columns `constants` substitutes
/// (the output expression of a subquery the planner pulls up, for one):
/// `x::int2` over `(SELECT 40000 AS x) s` is `40000::int2` once `s` is
/// pulled up (`pullup_replace_vars` precedes `eval_const_expressions`).
pub(crate) fn constant_in(
    node: Option<&ast::Node>,
    interp: &PgCatalog,
    constants: &Constants<'_>,
) -> Outcome {
    evaluate(
        node,
        interp,
        constants,
        |cooker, node| Some(cooker.cook(node)),
        Folder::planning(interp),
    )
}

/// What `node` gives executed, in a scope as [`constant_in`]'s.
pub(crate) fn executed_in(
    node: Option<&ast::Node>,
    interp: &PgCatalog,
    constants: &Constants<'_>,
) -> Outcome {
    let session = Session::declared(interp);
    evaluate(
        node,
        interp,
        constants,
        |cooker, node| Some(cooker.in_session(session.clone()).cook(node)),
        Folder::executing(interp).in_session(Session::executing(interp)),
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
    constants: &Constants<'_>,
    cook: impl FnOnce(&Cooker<'_>, &ast::Node) -> Option<Cooked>,
    folder: Folder<'_>,
) -> Outcome {
    let Some(node) = node else {
        return Outcome::Unknown;
    };
    let limit = NODE_LIMIT.get();
    if node.nodes().take(limit + 1).count() > limit {
        return Outcome::Unknown;
    }
    let Some(node) = replaced(node, constants) else {
        return Outcome::Unknown;
    };
    let node = &*node;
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

/// `node` with what it reads replaced by the constants `constants` knows (an
/// untyped literal as the `text` a subquery's output resolves it to), when
/// they are all it reads.
fn replaced<'n>(
    node: &'n ast::Node,
    constants: &Constants<'_>,
) -> Option<std::borrow::Cow<'n, ast::Node>> {
    use typedpg_pg_query::NodeRef;
    let reads = |n: &ast::Node| matches!(n, ast::Node::ColumnRef(_) | ast::Node::ParamRef(_));
    if reads(node) {
        return constants(node).map(|c| std::borrow::Cow::Owned(typed(&c)));
    }
    let mut closed = true;
    for (n, ..) in node.nodes() {
        match n {
            NodeRef::SubLink(_) | NodeRef::SetToDefault(_) => return None,
            NodeRef::ColumnRef(_) | NodeRef::ParamRef(_) => closed = false,
            _ => {}
        }
    }
    if closed {
        return Some(std::borrow::Cow::Borrowed(node));
    }
    let mut node = node.clone();
    let mut known = true;
    node.rewrite(&mut |_| true, &mut |n| {
        if reads(n) {
            match constants(n) {
                Some(c) => *n = typed(&c),
                None => known = false,
            }
        }
    });
    known.then_some(std::borrow::Cow::Owned(node))
}

/// The constant `value`, an untyped literal as `text`.
fn typed(value: &ast::Node) -> ast::Node {
    match value {
        ast::Node::AConst(c) if c.isnull || matches!(c.val, Some(ast::AConstValue::String(_))) => {
            cast(value.clone(), oid::TEXT)
        }
        value => value.clone(),
    }
}

/// The constant `value` of type `t`, as an [`Outcome::Value`] is one, or its
/// NULL.
pub(crate) fn literal(t: PgTypeOid, value: Option<&str>) -> ast::Node {
    let constant = ast::AConst {
        val: value.map(|v| ast::AConstValue::String(ast::String { sval: v.to_owned() })),
        isnull: value.is_none(),
        location: -1,
    };
    cast(
        ast::Node::AConst(constant.into()),
        if t == oid::UNKNOWN { oid::TEXT } else { t },
    )
}

/// `arg` cast to type `t`.
fn cast(arg: ast::Node, t: PgTypeOid) -> ast::Node {
    let type_name = ast::TypeName {
        type_oid: t.get(),
        typemod: -1,
        location: -1,
        ..Default::default()
    };
    ast::Node::TypeCast(
        ast::TypeCast {
            arg: Some(arg),
            type_name: Some(type_name.into()),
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
    compared(test, "=", when, interp)
}

/// Whether the condition `left op right` over constants is TRUE.
pub(crate) fn compared(
    left: Option<&ast::Node>,
    op: &str,
    right: Option<&ast::Node>,
    interp: &PgCatalog,
) -> Option<bool> {
    let name = ast::Node::String(
        ast::String {
            sval: op.to_owned(),
        }
        .into(),
    );
    let comparison = ast::AExpr {
        name: vec![Some(name)],
        lexpr: Some(left?.clone()),
        rexpr: Some(right?.clone()),
        location: -1,
        ..Default::default()
    };
    match operator(&comparison, interp) {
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
    compare_by(comparison(t)?, t, a, b)
}

/// How they compare by the btree comparison function `proc`.
pub(crate) fn compare_by(
    proc: PgProcOid,
    t: PgTypeOid,
    a: &str,
    b: &str,
) -> Option<std::cmp::Ordering> {
    // jsonb_cmp orders strings by the database's collation.
    order(proc, t, a, b).filter(|o| o.is_eq() || ![oid::JSONB, oid::JSONB_ARRAY].contains(&t))
}

/// Whether two values of type `t` are equal by that function.
pub(crate) fn equal_by(proc: PgProcOid, t: PgTypeOid, a: &str, b: &str) -> Option<bool> {
    Some(order(proc, t, a, b)?.is_eq())
}

fn order(proc: PgProcOid, t: PgTypeOid, a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let args = [(t.get(), Some(a)), (t.get(), Some(b))];
    match Session::UNKNOWN.call(proc.get(), oid::INT4, &args, false) {
        pg::Outcome::Value(order) => Some(order.parse::<i32>().ok()?.cmp(&0)),
        _ => None,
    }
}

/// The comparison function of type `t`'s own default btree operator class.
pub(crate) fn comparison(t: PgTypeOid) -> Option<PgProcOid> {
    PgProcOid::new(pg::comparison(t.get())?)
}

/// The place of `value`, of type `t`, among those of a type it compares with
/// whatever the session — an integer's in `int8`'s order, a date's in
/// `timestamp`'s — where that is an integer's.
pub(crate) fn rank(t: PgTypeOid, value: &str) -> Option<(PgTypeOid, i128)> {
    if let Some(number) = integer(t, value) {
        return Some((oid::INT8, number));
    }
    let point = point(t, value)?;
    Some(match t {
        oid::DATE if point != i128::MIN && point != i128::MAX => {
            (oid::TIMESTAMP, point * 86_400_000_000)
        }
        oid::DATE => (oid::TIMESTAMP, point),
        t => (t, point),
    })
}

/// The place of `label` among the labels of the enum type `t`
/// (`enumsortorder`). `None` when it isn't one, or another has its place.
pub(crate) fn enum_place(interp: &PgCatalog, t: PgTypeOid, label: &str) -> Option<f32> {
    let labels = interp.pg_enum.get(&t)?;
    let place = labels.iter().find(|e| e.enumlabel == label)?.enumsortorder;
    let tied = labels.iter().filter(|e| e.enumsortorder == place).count() > 1;
    (!tied).then_some(place)
}

/// An integer value's number.
pub(crate) fn integer(t: PgTypeOid, value: &str) -> Option<i128> {
    [oid::INT2, oid::INT4, oid::INT8]
        .contains(&t)
        .then(|| value.parse().ok())?
}
