//! What a condition proves NOT NULL: PG's `find_nonnullable_vars` /
//! `find_nonnullable_rels` (optimizer/util/clauses.c) over the raw AST.
//!
//! A qual that must be TRUE for a row to go on (WHERE, HAVING, an inner
//! join's ON, an aggregate's FILTER, a CASE branch's WHEN) proves every
//! column it is *strict* in non-NULL: had the column been NULL, the qual
//! would have been NULL — or, at the top level, at least not TRUE. The
//! callers turn these facts into narrower nullability ([`Facts`] on the
//! [`crate::nullability::NullabilityContext`]) and into PG's outer-join
//! reduction (`reduce_outer_joins`: a LEFT JOIN whose nullable side a
//! WHERE qual is strict in is an inner join).
//!
//! Strictness comes from the operators and functions the qual resolved to
//! (`pg_proc.proisstrict`, and the casts applied to their arguments): the
//! expression walk records it per node in a [`StrictLog`] while it types
//! the qual, since the raw AST doesn't say which function an operator is.
//! A node the log has no entry for proves nothing.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};

pub(crate) mod checks;
pub(crate) mod exprs;
mod logic;
pub(crate) mod plan_strict;
pub(crate) mod subst;

use logic::Clause;

use typedpg_pg_query::NodeBox;
use typedpg_pg_query::ast;

use crate::node_key::NodeKey;
use crate::pg_catalog::PgCatalog;
use crate::scope::Scope;

thread_local! {
    /// Set while a view's columns are read for the rows a DML statement
    /// writes through it (see [`without_narrowing`]).
    static DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with no qual proving anything: what a view's columns are over
/// any row of its base relation, not just those its WHERE passes.
pub(crate) fn without_narrowing<R>(f: impl FnOnce() -> R) -> R {
    let before = DISABLED.with(|d| d.replace(true));
    let out = f();
    DISABLED.with(|d| d.set(before));
    out
}

pub(crate) fn disabled() -> bool {
    DISABLED.with(|d| d.get())
}

thread_local! {
    /// The statement being analyzed locks rows (`FOR UPDATE` / `SHARE`).
    static ROW_LOCKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` noting whether the statement locks rows. Under READ COMMITTED a
/// locked row that was updated concurrently is re-fetched and re-joined
/// with the rows already read (EvalPlanQual): its WHERE is checked again,
/// but a foreign key's cross-row promise isn't — its new key may reference
/// a parent the statement's snapshot doesn't see.
pub(crate) fn with_row_locking<R>(locks: bool, f: impl FnOnce() -> R) -> R {
    let before = ROW_LOCKING.with(|d| d.replace(locks));
    let out = f();
    ROW_LOCKING.with(|d| d.set(before));
    out
}

/// Whether the statement being analyzed locks rows.
pub(crate) fn row_locking() -> bool {
    ROW_LOCKING.with(|d| d.get())
}

/// Which kind of node a [`StrictLog`] entry is about (entries are keyed by
/// the node's location; the kind keeps nodes of different kinds apart).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum StrictNode {
    /// An `A_Expr`: every operator it resolved to (BETWEEN and IN resolve
    /// several, all recorded at the A_Expr's location; a simple CASE's
    /// `test = value` is recorded at its WHEN's).
    Op,
    /// A plain function call (not an aggregate, a window call or a
    /// variadic call whose arguments were packed into an array).
    Func,
    /// An explicit cast.
    Cast,
    /// `x op ANY (SELECT …)` with strict comparisons.
    Sublink,
    /// An `A_Expr` comparison (`=`, `<>`, `<`, …) [`subst`] may compute
    /// over constants: a built-in operator over integer, numeric, float or
    /// boolean operands. Recorded as "strict" when every operator at the
    /// location is one.
    StdCompare,
    /// `StdCompare` over text operands (equality only, deterministic
    /// collation).
    TextEquality,
    /// `l IS [NOT] DISTINCT FROM r` whose left / right operand is non-NULL
    /// where the comparison is read.
    DistinctLeftNonNull,
    DistinctRightNonNull,
    /// An `A_Expr` (or a simple CASE's `test = value`, at its WHEN) whose
    /// every operator is a built-in comparison (`=` `<>` `<` `<=` `>` `>=`
    /// of `pg_catalog`, run by a `pg_catalog` function, returning
    /// boolean): what [`column_pred`] and the CHECK reading take it to be.
    /// A user-defined `=` (an exact-signature one on an enum or a domain,
    /// which beats the built-in) may mean anything.
    BuiltinCompare,
    /// A `BuiltinCompare` `=` whose operands reach it without a lossy
    /// conversion: each of the type the operator compares (domains read as
    /// their base type, a polymorphic operator's actual type), both
    /// integers, both `text` / `varchar`, or an untyped parameter or
    /// literal (read as the operator's type). Equal under it, a column
    /// and a parameter are equal as values of the column's type.
    ExactEquality,
    /// A call that resolved to `pg_catalog.num_nulls` /
    /// `pg_catalog.num_nonnulls` (not a user function of the name).
    NullCount,
    /// A call that resolved to `pg_catalog.array_position(anycompatiblearray,
    /// anycompatible)` (not a user function of the name).
    ArrayPosition,
    /// A call that resolved to `pg_catalog.isfinite` (not a user function
    /// of the name).
    IsFinite,
    /// An operator or function call that resolved to the built-in jsonb
    /// one: `?` (`jsonb_exists`), `?&` (`jsonb_exists_all`), `->` / `->>`
    /// by key (`jsonb_object_field[_text]`), `jsonb_typeof`.
    Jsonb(JsonbBuiltin),
    /// A COALESCE / GREATEST / LEAST whose common type keeps the integer,
    /// text and boolean constants [`subst`] folds exactly (no float, no
    /// typmod): its folded value is the one PG computes.
    ExactFold,
    /// A COALESCE / GREATEST / LEAST of a float type: it keeps an integer
    /// constant only up to the float's precision (`16777217::real` is
    /// 16777216).
    FloatFold,
    /// `StdCompare` with a float operand: integer constants compare as
    /// written only up to the float's precision.
    FloatCompare,
}

/// The built-in jsonb operators and functions a CHECK constraint's JSON
/// reading knows (see [`StrictNode::Jsonb`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum JsonbBuiltin {
    Exists,
    ExistsAll,
    Field,
    FieldText,
    Typeof,
}

impl JsonbBuiltin {
    /// The built-in `proname` resolved to.
    pub(crate) fn of(proname: &str) -> Option<JsonbBuiltin> {
        Some(match proname {
            "jsonb_exists" => JsonbBuiltin::Exists,
            "jsonb_exists_all" => JsonbBuiltin::ExistsAll,
            "jsonb_object_field" => JsonbBuiltin::Field,
            "jsonb_object_field_text" => JsonbBuiltin::FieldText,
            "jsonb_typeof" => JsonbBuiltin::Typeof,
            _ => return None,
        })
    }
}

/// What a node being trusted means: [`StrictLog::is_strict`], or the same
/// question asked of what a CHECK constraint resolved to when it was
/// created ([`TrustedNodes`]).
pub(crate) trait Trust {
    fn trusts(&self, location: i32, kind: StrictNode) -> bool;

    /// The routine the plain function call at `location` resolved to.
    fn call(&self, _location: i32) -> Option<crate::oid::PgProcOid> {
        None
    }
}

impl Trust for StrictLog {
    fn trusts(&self, location: i32, kind: StrictNode) -> bool {
        self.is_strict(location, kind)
    }

    fn call(&self, location: i32) -> Option<crate::oid::PgProcOid> {
        self.3.borrow().get(&location).copied()
    }
}

/// The nodes of a stored expression a [`StrictLog`] recorded as strict
/// (or as a built-in comparison, …) when the expression was resolved — as
/// PG keeps a CHECK constraint's operators and functions by OID — and the
/// type each untyped string literal in it was coerced to.
#[derive(Debug, Clone, Default)]
pub(crate) struct TrustedNodes {
    pub nodes: HashSet<(i32, StrictNode)>,
    pub literal_types: HashMap<i32, crate::oid::PgTypeOid>,
    /// The routine each plain function call resolved to, by location.
    pub calls: HashMap<i32, crate::oid::PgProcOid>,
}

impl TrustedNodes {
    /// The routine the plain call at `location` resolved to.
    pub(crate) fn call(&self, location: i32) -> Option<crate::oid::PgProcOid> {
        self.calls.get(&location).copied()
    }
}

impl Trust for TrustedNodes {
    fn trusts(&self, location: i32, kind: StrictNode) -> bool {
        location >= 0 && self.nodes.contains(&(location, kind))
    }

    fn call(&self, location: i32) -> Option<crate::oid::PgProcOid> {
        TrustedNodes::call(self, location)
    }
}

/// Per-node strictness recorded while a qual is typed, plus what the
/// `EXISTS` sublinks in it prove of the enclosing level's columns (keyed
/// by the sublink's location; see [`capture_correlation`]), the type
/// each untyped string literal was coerced to (by its location), and what
/// is known of the elements of the array an `op ANY / ALL (array)` reads
/// (by the expression's location; see [`StrictLog::note_array_elements`]).
#[derive(Debug, Default)]
pub(crate) struct StrictLog(
    RefCell<HashMap<(i32, StrictNode), bool>>,
    RefCell<HashMap<i32, Facts>>,
    RefCell<HashMap<i32, crate::oid::PgTypeOid>>,
    RefCell<HashMap<i32, crate::oid::PgProcOid>>,
    RefCell<HashMap<i32, ArrayElements>>,
    RefCell<HashMap<i32, Option<ResolvedOp>>>,
);

/// The operator a binary `A_Expr` resolved to, and the type its left
/// operand has once coerced to the operator's input (`exprType(leftarg)`
/// of the `OpExpr`): what `op_mergejoinable` / `op_hashjoinable` read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedOp {
    pub oid: crate::oid::PgOperatorOid,
    pub input_type: crate::oid::PgTypeOid,
}

/// The elements of the array an `x op ANY / ALL (array)` reads: their type
/// and what every non-NULL one of them is (nothing when the array's
/// collation is nondeterministic: its equality then holds between
/// different strings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArrayElements {
    pub elem_type: crate::oid::PgTypeOid,
    pub refine: crate::refine::Refinement,
}

impl StrictLog {
    /// Record what the elements of the array the `op ANY / ALL (array)` at
    /// `location` reads are. A node typed several times keeps only what
    /// holds of every reading.
    pub fn note_array_elements(&self, location: i32, elems: ArrayElements) {
        if location < 0 {
            return;
        }
        let mut map = self.4.borrow_mut();
        let merged = match map.remove(&location) {
            Some(before) if before.elem_type == elems.elem_type => ArrayElements {
                elem_type: elems.elem_type,
                refine: crate::refine::Refinement::either([&before.refine, &elems.refine]),
            },
            Some(before) => ArrayElements {
                elem_type: before.elem_type,
                refine: crate::refine::Refinement::NONE,
            },
            None => elems,
        };
        map.insert(location, merged);
    }

    /// What [`StrictLog::note_array_elements`] recorded at `location`.
    fn array_elements(&self, location: i32) -> Option<ArrayElements> {
        self.4.borrow().get(&location).cloned()
    }

    /// Record that the plain function call at `location` resolved to
    /// `proc`.
    pub fn note_call(&self, location: i32, proc: crate::oid::PgProcOid) {
        if location >= 0 {
            self.3.borrow_mut().insert(location, proc);
        }
    }

    /// Record that the binary operator call at `location` resolved to
    /// `op`. A node typed twice to different operators keeps none.
    pub fn note_operator(&self, location: i32, op: ResolvedOp) {
        if location < 0 {
            return;
        }
        let mut map = self.5.borrow_mut();
        let merged = match map.get(&location) {
            Some(before) if *before != Some(op) => None,
            _ => Some(op),
        };
        map.insert(location, merged);
    }

    /// The operator the binary operator call at `location` resolved to
    /// (see [`StrictLog::note_operator`]).
    pub fn operator_at(&self, location: i32) -> Option<ResolvedOp> {
        self.5.borrow().get(&location).copied().flatten()
    }

    /// Record that the untyped string literal at `location` was coerced
    /// to `type_oid`.
    pub fn note_literal_type(&self, location: i32, type_oid: crate::oid::PgTypeOid) {
        if location >= 0 {
            self.2.borrow_mut().insert(location, type_oid);
        }
    }

    /// Add what `other` (a log kept for part of the expression this one
    /// is about) recorded.
    pub fn absorb(&self, other: &StrictLog) {
        for (&(location, kind), &strict) in other.0.borrow().iter() {
            self.note(location, kind, strict);
        }
        self.2
            .borrow_mut()
            .extend(other.2.borrow().iter().map(|(k, v)| (*k, *v)));
        self.3
            .borrow_mut()
            .extend(other.3.borrow().iter().map(|(k, v)| (*k, *v)));
        for (&location, elems) in other.4.borrow().iter() {
            self.note_array_elements(location, elems.clone());
        }
        for (&location, op) in other.5.borrow().iter() {
            match op {
                Some(op) => self.note_operator(location, *op),
                None => {
                    self.5.borrow_mut().insert(location, None);
                }
            }
        }
    }

    /// What this log trusts, kept apart from it.
    pub fn trusted(&self) -> TrustedNodes {
        TrustedNodes {
            nodes: self
                .0
                .borrow()
                .iter()
                .filter(|(_, s)| **s)
                .map(|(k, _)| *k)
                .collect(),
            literal_types: self.2.borrow().clone(),
            calls: self.3.borrow().clone(),
        }
    }

    /// Record that the node of `kind` at `location` runs strict code
    /// (`strict`): a NULL input gives a NULL output. Several records for
    /// one node (BETWEEN's two comparisons) must all be strict.
    pub fn note(&self, location: i32, kind: StrictNode, strict: bool) {
        if location < 0 {
            return;
        }
        self.0
            .borrow_mut()
            .entry((location, kind))
            .and_modify(|s| *s &= strict)
            .or_insert(strict);
    }

    pub fn is_strict(&self, location: i32, kind: StrictNode) -> bool {
        location >= 0 && self.0.borrow().get(&(location, kind)) == Some(&true)
    }

    /// What [`StrictLog::note`] recorded for the node of `kind` at
    /// `location`, if anything.
    pub fn strictness(&self, location: i32, kind: StrictNode) -> Option<bool> {
        self.0.borrow().get(&(location, kind)).copied()
    }

    /// The function the plain call at `location` resolved to (see
    /// [`StrictLog::note_call`]).
    pub fn called_proc(&self, location: i32) -> Option<crate::oid::PgProcOid> {
        self.3.borrow().get(&location).copied()
    }

    /// Record what the `EXISTS` sublink at `location` being TRUE proves of
    /// the enclosing level (see [`capture_correlation`]).
    pub fn note_correlated(&self, location: i32, facts: Facts) {
        if location >= 0 {
            self.1.borrow_mut().insert(location, facts);
        }
    }

    fn correlated(&self, location: i32) -> Facts {
        self.1.borrow().get(&location).cloned().unwrap_or_default()
    }
}

thread_local! {
    /// The sublink / LATERAL subquery whose WHERE facts about the
    /// enclosing level are being captured: the `SelectStmt`, and what it
    /// deposited.
    static CORRELATION: RefCell<Option<(NodeKey<ast::SelectStmt>, Option<Facts>)>> = const { RefCell::new(None) };
}

/// Run `f` (the analysis of subquery `sel`), capturing what `sel`'s WHERE
/// proves of the columns of the levels around it — facts that hold
/// whenever `sel` returns a row: PG's `convert_EXISTS_sublink_to_join`
/// pulls an `EXISTS` up into a semi-join whose quals then count like an
/// inner join's. Only `sel` itself deposits (by address): not the queries
/// nested in it, nor a set operation's arms.
pub(crate) fn capture_correlation<R>(sel: &ast::SelectStmt, f: impl FnOnce() -> R) -> (R, Facts) {
    let key = NodeKey::of(sel);
    let before = CORRELATION.with(|c| c.replace(Some((key, None))));
    let out = f();
    let got = CORRELATION.with(|c| c.replace(before));
    let facts = got.and_then(|(_, f)| f).unwrap_or_default();
    (out, facts)
}

/// Deposit what `sel`'s WHERE proves of the enclosing levels, if `sel` is
/// the subquery being captured (see [`capture_correlation`]). Expression
/// facts stay behind: they may speak of `sel`'s own columns. So do the
/// clauses: they are over the entries of `sel`'s own FROM, named as there
/// (an alias of the enclosing level may be another entry of the same name).
pub(crate) fn deposit_correlation(sel: &ast::SelectStmt, mut facts: Facts) {
    let key = NodeKey::of(sel);
    facts.exprs.clear();
    facts.expr_preds.clear();
    facts.clauses.clear();
    facts.joint_clauses.clear();
    CORRELATION.with(|c| {
        if let Some((k, slot)) = c.borrow_mut().as_mut()
            && *k == key
        {
            *slot = Some(facts);
        }
    });
}

/// What a subquery's level proves of its own rows (see [`capture_own`]):
/// its WHERE's facts about its own FROM entries, those entries (alias and
/// relation), and the column its single target is, when it is one.
#[derive(Debug, Clone, Default)]
pub(crate) struct OwnRows {
    pub facts: Facts,
    pub sources: Vec<(String, Option<crate::oid::PgClassOid>)>,
    pub target: Option<Col>,
}

thread_local! {
    /// The subquery whose own rows' facts are being captured: the
    /// `SelectStmt`, and what it deposited.
    static OWN_ROWS: RefCell<Option<(NodeKey<ast::SelectStmt>, Option<OwnRows>)>> = const { RefCell::new(None) };
}

/// Run `f` (the analysis of subquery `sel`), capturing what `sel`'s level
/// proves of its own rows (see [`OwnRows`]), when every row it returns
/// passed its WHERE. Only `sel` itself deposits, by address.
pub(crate) fn capture_own<R>(sel: &ast::SelectStmt, f: impl FnOnce() -> R) -> (R, Option<OwnRows>) {
    let key = NodeKey::of(sel);
    let before = OWN_ROWS.with(|c| c.replace(Some((key, None))));
    let out = f();
    let got = OWN_ROWS.with(|c| c.replace(before));
    (out, got.and_then(|(_, own)| own))
}

/// Deposit what `sel`'s level proves of its own rows, if `sel` is the
/// subquery being captured (see [`capture_own`]).
pub(crate) fn deposit_own(sel: &ast::SelectStmt, mut own: OwnRows) {
    let key = NodeKey::of(sel);
    own.facts.exprs.clear();
    own.facts.expr_preds.clear();
    // The caller moves the facts to another entry (`Facts::moved`), which
    // drops a clause rather than rename its columns: none would be read.
    own.facts.clauses.clear();
    own.facts.joint_clauses.clear();
    OWN_ROWS.with(|c| {
        if let Some((k, slot)) = c.borrow_mut().as_mut()
            && *k == key
        {
            *slot = Some(own);
        }
    });
}

/// Whether some query is capturing `sel`'s own rows' facts.
pub(crate) fn own_wanted(sel: &ast::SelectStmt) -> bool {
    let key = NodeKey::of(sel);
    OWN_ROWS.with(|c| c.borrow().as_ref().is_some_and(|(k, _)| *k == key))
}

/// Whether some query is capturing `sel`'s correlation facts.
pub(crate) fn correlation_wanted(sel: &ast::SelectStmt) -> bool {
    let key = NodeKey::of(sel);
    CORRELATION.with(|c| c.borrow().as_ref().is_some_and(|(k, _)| *k == key))
}

/// A column of a FROM entry: `(alias, column)`.
pub(crate) type Col = (String, String);

/// How a constant was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LitKind {
    /// An integer (`1`).
    Integer,
    /// A string (`'1'`), cast or not.
    String,
    /// `true` / `false` (or a bare boolean column, which is `col = true`).
    Boolean,
    /// A number with a fraction or an exponent, or too large for an
    /// `int4` (`1.5`, `1e3`, `3000000000`: a `numeric` or `int8`
    /// constant, as the lexer leaves it).
    Numeric,
    /// Not written in the query: a point of an ordered type (see
    /// [`crate::refine_bounds`]), from what is known of other values (the
    /// bound of an array's elements `x < ANY (arr)` compares with). Its
    /// text is [`Literal::point`]'s, read only in that type's order.
    Point(crate::refine_bounds::OrdKind),
}

/// A constant a column is compared with: its text and how it was written.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Literal {
    pub text: String,
    pub kind: LitKind,
}

impl Literal {
    pub fn boolean(value: bool) -> Literal {
        Literal {
            text: value.to_string(),
            kind: LitKind::Boolean,
        }
    }

    pub fn is_integer(&self) -> bool {
        self.kind == LitKind::Integer
    }

    /// Point `p` of an ordered type of kind `kind`.
    pub fn point(
        kind: crate::refine_bounds::OrdKind,
        p: crate::refine_bounds::OrdPoint,
    ) -> Literal {
        use crate::refine_bounds::OrdPoint;
        Literal {
            text: match p {
                OrdPoint::NegInfinity => "-inf".to_owned(),
                OrdPoint::Infinity => "inf".to_owned(),
                OrdPoint::NaN => "nan".to_owned(),
                OrdPoint::Finite(n) => n.to_string(),
            },
            kind: LitKind::Point(kind),
        }
    }

    /// The point a [`Literal::point`] of kind `kind` is.
    pub fn as_point(
        &self,
        kind: crate::refine_bounds::OrdKind,
    ) -> Option<crate::refine_bounds::OrdPoint> {
        use crate::refine_bounds::{Num, OrdPoint};
        if self.kind != LitKind::Point(kind) {
            return None;
        }
        Some(match self.text.as_str() {
            "-inf" => OrdPoint::NegInfinity,
            "inf" => OrdPoint::Infinity,
            "nan" => OrdPoint::NaN,
            n => OrdPoint::Finite(Num::parse(n)?),
        })
    }
}

/// An ordering comparison of a column with a constant (`c < v`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    fn parse(op: &str) -> Option<CmpOp> {
        match op {
            "<" => Some(CmpOp::Lt),
            "<=" => Some(CmpOp::Le),
            ">" => Some(CmpOp::Gt),
            ">=" => Some(CmpOp::Ge),
            _ => None,
        }
    }

    /// `v op c` as `c op' v`.
    fn flipped(self) -> CmpOp {
        match self {
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Le => CmpOp::Ge,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Ge => CmpOp::Le,
        }
    }

    /// `NOT (c op v)` for a non-NULL `c`, under a total order.
    pub fn negated(self) -> CmpOp {
        match self {
            CmpOp::Lt => CmpOp::Ge,
            CmpOp::Le => CmpOp::Gt,
            CmpOp::Gt => CmpOp::Le,
            CmpOp::Ge => CmpOp::Lt,
        }
    }
}

/// What holds of a column's value *when it is non-NULL*: what a qual that
/// is TRUE, or a qual that is not TRUE, says of it (`kind = 'a'` not TRUE:
/// a non-NULL `kind` isn't `'a'`). As a literal of a CHECK constraint, what
/// the constraint not being FALSE says (`kind = 'a'` is NULL for a NULL
/// `kind`). The constants are never NULL.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ValPred {
    /// One of these (`c = v`, `c IN (…)`, `c = ANY (…)`).
    In(Vec<Literal>),
    /// None of these (`c <> v`, `c NOT IN (…)`, `c <> ALL (…)`).
    NotIn(Vec<Literal>),
    /// `c op v`.
    Cmp(CmpOp, Literal),
    /// Every predicate of one of the arms (an OR of conditions on the
    /// column: `n < 0 OR n BETWEEN 5 AND 7 OR n IN (20, 30)`). A
    /// [`checks::Space`] reads it exactly where it tests a value, and as
    /// the hull of its arms where it computes bounds (a refinement's range
    /// is a single interval). One arm is a conjunction.
    AnyOf(Vec<Vec<ValPred>>),
}

impl ValPred {
    /// What the comparison not being TRUE says of a non-NULL column. For
    /// [`ValPred::AnyOf`], De Morgan's laws: a non-NULL column compared
    /// with non-NULL constants makes every comparison TRUE or FALSE.
    pub fn negated(&self) -> ValPred {
        match self {
            ValPred::In(vs) => ValPred::NotIn(vs.clone()),
            ValPred::NotIn(vs) => ValPred::In(vs.clone()),
            ValPred::Cmp(op, v) => ValPred::Cmp(op.negated(), v.clone()),
            // NOT (A1 OR A2): NOT A1 AND NOT A2, one arm; NOT (p AND q):
            // NOT p OR NOT q.
            ValPred::AnyOf(arms) => ValPred::AnyOf(vec![
                arms.iter()
                    .map(|arm| match arm.as_slice() {
                        [p] => p.negated(),
                        _ => ValPred::AnyOf(arm.iter().map(|p| vec![p.negated()]).collect()),
                    })
                    .collect(),
            ]),
        }
    }
}

/// The most arms a [`ValPred::AnyOf`] an OR merges into keeps (beyond, the
/// OR says nothing of the column but the value set its arms' `IN`s make).
const MAX_ARMS: usize = 32;

/// What a condition proves:
///
/// - `columns` / `rels`: columns non-NULL and FROM entries not
///   null-extended (a column proven non-NULL also proves its entry);
/// - `nulls`: columns proven NULL;
/// - `disjunctions`: sets of columns at least one of which is non-NULL
///   (`a IS NOT NULL OR b IS NOT NULL`, `num_nonnulls(a, b) > 0`);
/// - `equals`: columns proven equal to a constant (`kind = 'a'`);
/// - `params`: columns proven equal to a query parameter (`kind = $1`,
///   by its number) under their type's built-in equality, with no lossy
///   conversion of either side ([`param_facts`]): one value for the
///   whole execution, though not one the reasoning knows;
/// - `preds`: what holds of a column's value if it is non-NULL
///   ([`ValPred`]: `kind <> 'b'`, `kind IN ('a', 'b')`, `lvl >= 10`, or a
///   CASE branch's `kind = 'a'` not being TRUE).
/// - `exprs`: expressions other than a column proven non-NULL, by
///   [`exprs::key`] (`j ->> 'k' IS NOT NULL`, `max(b) > 0` in HAVING) —
///   only ones that give the same value wherever they are evaluated for
///   a row (see [`exprs::reusable`]);
/// - `expr_preds`: what holds of an expression's value if it is non-NULL,
///   by [`exprs::key`] and the routines its calls resolved to (see
///   [`logic::read::Subject`]): `char_length(message) <= 72` under a CHECK;
/// - `same`: `(target, source)` pairs of columns, where `target`
///   non-NULL means `source` is non-NULL and equal to it under the
///   built-in equality (`a.x = b.y`: both ways; an outer join's ON, only
///   from the nullable side's column to the preserved one's). What holds
///   of `source`'s value holds of `target`'s ([`equivalence_facts`]);
/// - `clauses`: the ways a qual that is TRUE for the row can be so, over
///   one FROM entry's columns ([`qual_clauses`]) — or, in a CASE branch
///   after it, the ways a WHEN that is not TRUE can be so
///   ([`qual_clauses_not_true`]): each a `(alias, clause)` the entry's
///   CHECK reasoning is solved with, as knowledge of its row;
/// - `joint_clauses`: the ways a WHERE conjunct over *several* FROM
///   entries' columns can be TRUE ([`qual_clauses`]), each a clause whose
///   literals name columns by [`joint_name`] (`alias\u{4}column`). Solved
///   over the entries it links at once, so one entry's CHECK refutes an
///   alternative of another's. They hold past WHERE alone: only
///   [`crate::nullability::NullabilityContext::add_where_facts`] keeps
///   them.
///
/// The last six feed the reasoning with CHECK constraints and
/// COALESCE / GREATEST / LEAST (see [`checks`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    pub columns: HashSet<Col>,
    pub rels: HashSet<String>,
    pub nulls: HashSet<Col>,
    pub disjunctions: Vec<BTreeSet<Col>>,
    pub equals: HashMap<Col, Literal>,
    pub params: HashMap<Col, i32>,
    pub preds: Vec<(Col, ValPred)>,
    pub exprs: HashSet<String>,
    pub expr_preds: Vec<(String, Vec<crate::oid::PgProcOid>, ValPred)>,
    pub same: Vec<(Col, Col)>,
    pub clauses: Vec<(String, Clause)>,
    pub joint_clauses: Vec<Clause>,
}

/// The separator between a FROM entry's alias and a column in a joint
/// clause's literal names (`alias\u{4}column`, see [`Facts::joint_clauses`]):
/// no identifier contains a control character, and it differs from the
/// `\u{1}` hidden-column, `\u{2}` subject and `\u{3}` atom prefixes.
pub(crate) const JOINT_SEP: char = '\u{4}';

/// The literal name [`qual_clauses`] gives column `column` of FROM entry
/// `alias` when it reads a conjunct over several entries.
pub(crate) fn joint_name(alias: &str, column: &str) -> String {
    let mut out = String::with_capacity(alias.len() + column.len() + 1);
    out.push_str(alias);
    out.push(JOINT_SEP);
    out.push_str(column);
    out
}

/// The `(alias, column)` a joint clause's literal name gives; `None` for a
/// name that is no column's (a hidden column, an expression subject or an
/// atom).
pub(crate) fn joint_split(name: &str) -> Option<(&str, &str)> {
    if matches!(name.chars().next(), Some('\u{1}' | '\u{2}' | '\u{3}')) {
        return None;
    }
    let (alias, column) = name.split_once(JOINT_SEP)?;
    (!alias.is_empty() && !column.is_empty()).then_some((alias, column))
}

/// The FROM entry aliases a joint clause names (the ones its column
/// literals decode to).
pub(crate) fn joint_aliases(clause: &Clause) -> BTreeSet<String> {
    clause
        .names()
        .filter_map(|n| joint_split(n).map(|(a, _)| a.to_owned()))
        .collect()
}

impl Facts {
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
            && self.rels.is_empty()
            && self.nulls.is_empty()
            && self.disjunctions.is_empty()
            && self.equals.is_empty()
            && self.params.is_empty()
            && self.preds.is_empty()
            && self.exprs.is_empty()
            && self.expr_preds.is_empty()
            && self.same.is_empty()
            && self.clauses.is_empty()
            && self.joint_clauses.is_empty()
    }

    fn pred(col: Col, pred: ValPred) -> Facts {
        let mut f = Facts::default();
        f.preds.push((col, pred));
        f
    }

    /// Add the quals' clauses ([`qual_clauses`]) not already kept.
    pub(crate) fn add_clauses(&mut self, clauses: impl IntoIterator<Item = (String, Clause)>) {
        for c in clauses {
            if !self.clauses.contains(&c) {
                self.clauses.push(c);
            }
        }
    }

    /// Add the joint clauses ([`qual_clauses`]) not already kept.
    pub(crate) fn add_joint_clauses(&mut self, clauses: impl IntoIterator<Item = Clause>) {
        for c in clauses {
            if !self.joint_clauses.contains(&c) {
                self.joint_clauses.push(c);
            }
        }
    }

    /// Drop the clauses that may speak of a value a grouping set nulls out:
    /// one naming a `(alias, column)` in `grouping_omitted`, or an
    /// expression subject or opaque atom, whose columns it doesn't name.
    /// Read after grouping, such a value is not the row's the clause is
    /// solved as (see
    /// [`crate::nullability::NullabilityContext::add_local_facts`]).
    pub(crate) fn drop_ungrouped_clauses(&mut self, grouping_omitted: &HashSet<(String, String)>) {
        if grouping_omitted.is_empty() {
            return;
        }
        self.clauses.retain(|(alias, clause)| {
            let named = |n: &String| {
                n.starts_with('\u{2}') || grouping_omitted.contains(&(alias.clone(), n.clone()))
            };
            !clause.arms.iter().flatten().any(|l| match l {
                logic::Lit::Atom { .. } => true,
                logic::Lit::Val(n, _) | logic::Lit::IsNull(n) | logic::Lit::NotNull(n) => named(n),
                logic::Lit::SomeNonNull(ns) | logic::Lit::AllNonNull(ns) => ns.iter().any(named),
                logic::Lit::Other => false,
            })
        });
    }

    pub fn column(alias: &str, column: &str) -> Facts {
        let mut f = Facts::default();
        f.columns.insert((alias.to_owned(), column.to_owned()));
        f.rels.insert(alias.to_owned());
        f
    }

    pub fn rel(alias: &str) -> Facts {
        let mut f = Facts::default();
        f.rels.insert(alias.to_owned());
        f
    }

    fn null(col: Col) -> Facts {
        let mut f = Facts::default();
        f.nulls.insert(col);
        f
    }

    fn disjunction(cols: BTreeSet<Col>) -> Facts {
        let mut f = Facts::default();
        match cols.len() {
            0 => {}
            1 => {
                let (a, c) = cols.into_iter().next().expect("one column");
                return Facts::column(&a, &c);
            }
            _ => f.disjunctions.push(cols),
        }
        f
    }

    /// Both hold.
    pub fn union(mut self, other: Facts) -> Facts {
        self.columns.extend(other.columns);
        self.rels.extend(other.rels);
        self.nulls.extend(other.nulls);
        for d in other.disjunctions {
            if !self.disjunctions.contains(&d) {
                self.disjunctions.push(d);
            }
        }
        for (c, v) in other.equals {
            self.equals.entry(c).or_insert(v);
        }
        for (c, n) in other.params {
            self.params.entry(c).or_insert(n);
        }
        for p in other.preds {
            if !self.preds.contains(&p) {
                self.preds.push(p);
            }
        }
        self.exprs.extend(other.exprs);
        for p in other.expr_preds {
            if !self.expr_preds.contains(&p) {
                self.expr_preds.push(p);
            }
        }
        for e in other.same {
            if !self.same.contains(&e) {
                self.same.push(e);
            }
        }
        for c in other.clauses {
            if !self.clauses.contains(&c) {
                self.clauses.push(c);
            }
        }
        for c in other.joint_clauses {
            if !self.joint_clauses.contains(&c) {
                self.joint_clauses.push(c);
            }
        }
        self
    }

    /// Everything these facts say of column `c`'s value if it is
    /// non-NULL: its predicates, and its constant.
    pub(crate) fn preds_of(&self, c: &Col) -> Vec<ValPred> {
        let mut out: Vec<ValPred> = self
            .preds
            .iter()
            .filter(|(pc, _)| pc == c)
            .map(|(_, p)| p.clone())
            .collect();
        if let Some(v) = self.equals.get(c) {
            let p = ValPred::In(vec![v.clone()]);
            if !out.contains(&p) {
                out.push(p);
            }
        }
        out
    }

    /// The constants a column is known to be one of (if non-NULL).
    fn one_of(&self, c: &Col) -> Option<Vec<Literal>> {
        if let Some(v) = self.equals.get(c) {
            return Some(vec![v.clone()]);
        }
        self.preds.iter().find_map(|(pc, p)| match p {
            ValPred::In(vs) if pc == c => Some(vs.clone()),
            _ => None,
        })
    }

    /// One of the two holds: what both prove, plus "at least one of" the
    /// columns each proves (a witness per side).
    fn intersect(self, other: &Facts) -> Facts {
        let witness = |f: &Facts| -> Option<BTreeSet<Col>> {
            if !f.columns.is_empty() {
                Some(f.columns.iter().cloned().collect())
            } else {
                f.disjunctions.iter().min_by_key(|d| d.len()).cloned()
            }
        };
        let either = match (witness(&self), witness(other)) {
            (Some(a), Some(b)) => Some(a.into_iter().chain(b).collect::<BTreeSet<Col>>()),
            _ => None,
        };
        let mut out = Facts {
            columns: self
                .columns
                .iter()
                .filter(|c| other.columns.contains(*c))
                .cloned()
                .collect(),
            rels: self
                .rels
                .iter()
                .filter(|r| other.rels.contains(*r))
                .cloned()
                .collect(),
            nulls: self
                .nulls
                .iter()
                .filter(|c| other.nulls.contains(*c))
                .cloned()
                .collect(),
            disjunctions: self
                .disjunctions
                .iter()
                .filter(|d| other.disjunctions.contains(d))
                .cloned()
                .collect(),
            equals: self
                .equals
                .iter()
                .filter(|(c, v)| other.equals.get(*c) == Some(*v))
                .map(|(c, v)| (c.clone(), v.clone()))
                .collect(),
            params: self
                .params
                .iter()
                .filter(|(c, n)| other.params.get(*c) == Some(*n))
                .map(|(c, n)| (c.clone(), *n))
                .collect(),
            preds: self
                .preds
                .iter()
                .filter(|p| other.preds.contains(p))
                .cloned()
                .collect(),
            exprs: self
                .exprs
                .iter()
                .filter(|e| other.exprs.contains(*e))
                .cloned()
                .collect(),
            expr_preds: self
                .expr_preds
                .iter()
                .filter(|p| other.expr_preds.contains(p))
                .cloned()
                .collect(),
            same: self
                .same
                .iter()
                .filter(|e| other.same.contains(e))
                .cloned()
                .collect(),
            // One side or the other holds: a clause both prove holds
            // whichever it was.
            clauses: self
                .clauses
                .iter()
                .filter(|c| other.clauses.contains(c))
                .cloned()
                .collect(),
            joint_clauses: self
                .joint_clauses
                .iter()
                .filter(|c| other.joint_clauses.contains(c))
                .cloned()
                .collect(),
        };
        // `kind = 'a' OR kind = 'b'`: one of the constants either side
        // allows.
        let mut cols: Vec<&Col> = self
            .equals
            .keys()
            .chain(self.preds.iter().map(|(c, _)| c))
            .collect();
        cols.sort();
        cols.dedup();
        for c in cols {
            if let (Some(mut a), Some(b)) = (self.one_of(c), other.one_of(c)) {
                for v in b {
                    if !a.contains(&v) {
                        a.push(v);
                    }
                }
                let p = (c.clone(), ValPred::In(a));
                if !out.preds.contains(&p) {
                    out.preds.push(p);
                }
            }
            // `n < 0 OR n BETWEEN 5 AND 7`: what one side or the other says
            // of the column (beyond a plain union of value sets, above).
            let (a, b) = (self.preds_of(c), other.preds_of(c));
            let plain = |ps: &[ValPred]| matches!(ps, [ValPred::In(_)]);
            if a.is_empty() || b.is_empty() || (plain(&a) && plain(&b)) {
                continue;
            }
            // An arm that is itself an OR of arms is spliced in.
            let arms_of = |ps: Vec<ValPred>| match <[ValPred; 1]>::try_from(ps) {
                Ok([ValPred::AnyOf(arms)]) => arms,
                Ok([p]) => vec![vec![p]],
                Err(ps) => vec![ps],
            };
            let mut arms = arms_of(a);
            for arm in arms_of(b) {
                if !arms.contains(&arm) {
                    arms.push(arm);
                }
            }
            if arms.len() > MAX_ARMS {
                continue;
            }
            let p = (c.clone(), ValPred::AnyOf(arms));
            if !out.preds.contains(&p) {
                out.preds.push(p);
            }
        }
        if let Some(d) = either
            && !d.iter().any(|c| out.columns.contains(c))
            && !out.disjunctions.contains(&d)
            && d.len() > 1
        {
            out.disjunctions.push(d);
        }
        out
    }

    /// Only the facts about the FROM entries named in `aliases`.
    /// These facts with every column of `from` read as the same column of
    /// `to`, and nothing about any other entry.
    pub fn moved(&self, from: &str, to: &str) -> Facts {
        let one: HashSet<String> = std::iter::once(from.to_owned()).collect();
        let mut f = self.clone().restricted_to(&one);
        let mv = |(_, c): &Col| (to.to_owned(), c.clone());
        f.columns = f.columns.iter().map(mv).collect();
        f.rels = f.rels.iter().map(|_| to.to_owned()).collect();
        f.nulls = f.nulls.iter().map(mv).collect();
        f.disjunctions = f
            .disjunctions
            .iter()
            .map(|d| d.iter().map(mv).collect())
            .collect();
        f.equals = f.equals.iter().map(|(c, l)| (mv(c), l.clone())).collect();
        f.params = f.params.iter().map(|(c, n)| (mv(c), *n)).collect();
        f.preds = f.preds.iter().map(|(c, p)| (mv(c), p.clone())).collect();
        f.same = f.same.iter().map(|(a, b)| (mv(a), mv(b))).collect();
        f.exprs.clear();
        f.expr_preds.clear();
        // The clauses would have to be renamed with the entry: dropped.
        f.clauses.clear();
        f.joint_clauses.clear();
        f
    }

    /// These facts with entry `from` named `to`. Expression facts name
    /// entries by the query's text: kept only with `keep_exprs` (`from`
    /// keeps answering to that text).
    pub fn renamed(mut self, from: &str, to: &str, keep_exprs: bool) -> Facts {
        let mv = |c: Col| if c.0 == from { (to.to_owned(), c.1) } else { c };
        self.columns = self.columns.into_iter().map(mv).collect();
        self.rels = self
            .rels
            .into_iter()
            .map(|a| if a == from { to.to_owned() } else { a })
            .collect();
        self.nulls = self.nulls.into_iter().map(mv).collect();
        self.disjunctions = self
            .disjunctions
            .into_iter()
            .map(|d| d.into_iter().map(mv).collect())
            .collect();
        self.equals = self.equals.into_iter().map(|(c, l)| (mv(c), l)).collect();
        self.params = self.params.into_iter().map(|(c, n)| (mv(c), n)).collect();
        self.preds = self.preds.into_iter().map(|(c, p)| (mv(c), p)).collect();
        self.same = self.same.into_iter().map(|(a, b)| (mv(a), mv(b))).collect();
        // A clause speaks of its entry's columns by name: renaming the
        // entry would need the same there, so those about it are dropped.
        self.clauses.retain(|(a, _)| a != from);
        // A joint clause named every entry it reads: dropped whole.
        self.joint_clauses.clear();
        if !keep_exprs {
            self.exprs.clear();
            self.expr_preds.clear();
        }
        self
    }

    pub fn restricted_to(mut self, aliases: &HashSet<String>) -> Facts {
        self.columns.retain(|(a, _)| aliases.contains(a));
        self.rels.retain(|a| aliases.contains(a));
        self.nulls.retain(|(a, _)| aliases.contains(a));
        self.disjunctions
            .retain(|d| d.iter().all(|(a, _)| aliases.contains(a)));
        self.equals.retain(|(a, _), _| aliases.contains(a));
        self.params.retain(|(a, _), _| aliases.contains(a));
        self.preds.retain(|((a, _), _)| aliases.contains(a));
        self.same
            .retain(|((a, _), (b, _))| aliases.contains(a) && aliases.contains(b));
        self.clauses.retain(|(a, _)| aliases.contains(a));
        // A joint clause speaks of every entry it names: kept only when all
        // of them are.
        self.joint_clauses
            .retain(|c| joint_aliases(c).iter().all(|a| aliases.contains(a)));
        self
    }
}

/// The aliases of `scope`'s own FROM entries (not the LATERAL / outer
/// tiers): the entries a fact of this query level may speak about.
pub(crate) fn own_aliases(scope: &Scope) -> HashSet<String> {
    scope.sources.iter().map(|s| s.alias.clone()).collect()
}

/// Intersection of the facts of every node (`None` when there is none).
fn intersection<'a>(
    nodes: impl IntoIterator<Item = Option<&'a ast::Node>>,
    mut f: impl FnMut(Option<&'a ast::Node>) -> Facts,
) -> Facts {
    let mut acc: Option<Facts> = None;
    for n in nodes {
        let facts = f(n);
        acc = Some(match acc {
            None => facts,
            Some(a) => a.intersect(&facts),
        });
    }
    acc.unwrap_or_default()
}

/// PG's `find_nonnullable_vars(clause)` (with `find_nonnullable_rels`'
/// whole-row entries): what `node` being TRUE (`top_level`) — or merely
/// non-NULL (below the top level) — proves non-NULL. Column references
/// resolve against `scope`, as the qual's own resolution did.
pub(crate) fn nonnullable(
    node: Option<&ast::Node>,
    top_level: bool,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) -> Facts {
    if disabled() {
        return Facts::default();
    }
    let mut facts = nonnullable_node(node, top_level, scope, log, snapshot);
    // The node itself is non-NULL (TRUE, at the top level).
    if exprs::reusable(node, scope, snapshot) {
        facts.exprs.insert(exprs::key(node));
    }
    // A TRUE qual is neither FALSE nor NULL: so is every column it would
    // be FALSE or NULL for if that column were NULL. (AND / OR combine
    // what their arms prove.)
    if top_level && !is_and_or(node) {
        facts = facts.union(substituted(node, scope, log, snapshot, |v| {
            matches!(v, subst::Val::Null | subst::Val::Bool(false))
        }));
    }
    // A qual TRUE for every row past it is also knowledge of that row for
    // the CHECK reasoning of each FROM entry it reads the columns of.
    if top_level {
        let (clauses, joint) = qual_clauses(node, scope, log, snapshot);
        facts.add_clauses(clauses);
        facts.add_joint_clauses(joint);
    }
    facts
}

/// The clauses a qual that is TRUE for every row past it (`node`) proves of
/// each FROM entry's row (see [`Facts::clauses`]): its top-level conjuncts
/// read over one entry's columns — and, over several (see
/// [`Facts::joint_clauses`]), read together.
///
/// Only a conjunct whose every column reference resolves to a column of one
/// entry of this level's own FROM — a source that scans a relation, so that
/// the names are the ones its CHECK constraints are read over — is read as
/// that entry's ([`relation_sources`]), and not one calling a routine whose
/// value is not the row's (an aggregate or window function,
/// [`non_row_call`]). A conjunct reading several such entries is read over
/// all of them, each column named `alias\u{4}column` ([`joint_name`]); a
/// sublink, an outer level's column or anything the reading can't place is
/// left out: the flat facts still cover it. The qual is TRUE there, so it is
/// read exactly ([`logic::Cx::exact`]): the arms are the ways for it to be
/// so. An empty arm list is FALSE — no row is one the qual passes.
fn qual_clauses(
    node: Option<&ast::Node>,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) -> (Vec<(String, Clause)>, Vec<Clause>) {
    let Some(node) = node else {
        return (Vec::new(), Vec::new());
    };
    // The conjuncts and the relation entries they read, before reading any:
    // most quals have none, and nothing of the log's words is needed then.
    let mut single: Vec<(&ast::Node, &crate::scope::TableSource)> = Vec::new();
    let mut joint: Vec<(&ast::Node, Vec<&crate::scope::TableSource>)> = Vec::new();
    for conjunct in logic::conjuncts(Some(node)).into_iter().flatten() {
        let Some(sources) = relation_sources(conjunct, scope) else {
            continue;
        };
        match sources.as_slice() {
            [] => {}
            [source] => single.push((conjunct, source)),
            // Only a disjunctive conjunct is worth reading over several
            // entries: one entry's constraints may refute an alternative
            // and leave another's. Anything else over several entries (a
            // join's `t.id = u.id`) reads to opaque atoms, which tie no
            // entry to another, or to what the flat facts already say.
            _ if disjunctive(conjunct) => joint.push((conjunct, sources)),
            _ => {}
        }
    }
    if single.is_empty() && joint.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let trust = log.trusted();
    let mut out: Vec<(String, Clause)> = Vec::new();
    for (conjunct, source) in single {
        if non_row_call(conjunct, &trust, snapshot) {
            continue;
        }
        let Some(clauses) = one_entry_cx(source, &trust, snapshot, |cx| {
            logic::cnf(Some(conjunct), cx)
        }) else {
            continue;
        };
        for arms in clauses {
            // No arm: FALSE, which no row of the entry is. Otherwise a
            // clause of nothing but `Lit::Other` proves nothing.
            if arms.is_empty()
                || arms
                    .iter()
                    .any(|arm| arm.iter().any(|l| !matches!(l, logic::Lit::Other)))
            {
                out.push((source.alias.clone(), logic::Clause { arms }));
            }
        }
    }
    let mut out_joint: Vec<Clause> = Vec::new();
    for (conjunct, sources) in joint {
        if non_row_call(conjunct, &trust, snapshot) {
            continue;
        }
        let Some(clauses) = joint_cx(&sources, scope, &trust, snapshot, |cx| {
            logic::cnf(Some(conjunct), cx)
        }) else {
            continue;
        };
        for arms in clauses {
            if arms.is_empty()
                || arms
                    .iter()
                    .any(|arm| arm.iter().any(|l| !matches!(l, logic::Lit::Other)))
            {
                out_joint.push(logic::Clause { arms });
            }
        }
    }
    (out, out_joint)
}

/// The clauses a qual that is *not* TRUE for the row (`node`, a CASE's WHEN
/// in a branch after it) proves of each FROM entry's row: the ways it can be
/// not TRUE, read over one entry's columns (see [`Facts::clauses`]).
///
/// The whole node is read at once and negatively ([`logic::dnf`] with
/// `positive = false`, plain: not TRUE, not FALSE): `NOT (A AND B)` is
/// `NOT A OR NOT B`, not a conjunction of what each side being not TRUE
/// says, so it is no per-conjunct reading. Only a node whose column
/// references all name one relation entry scanned as itself
/// ([`one_relation_source`]) is read, and none calling a routine whose value
/// is not the row's (an aggregate or window function, [`non_row_call`]).
pub(crate) fn qual_clauses_not_true(
    node: Option<&ast::Node>,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) -> Vec<(String, Clause)> {
    if disabled() {
        return Vec::new();
    }
    let Some(node) = node else {
        return Vec::new();
    };
    let Some(source) = one_relation_source(node, scope) else {
        return Vec::new();
    };
    let trust = log.trusted();
    if non_row_call(node, &trust, snapshot) {
        return Vec::new();
    }
    // Past the reading's size: nothing.
    let Some(arms) = one_entry_cx(source, &trust, snapshot, |cx| {
        let plain = logic::Cx {
            exact: false,
            ..*cx
        };
        logic::dnf(Some(node), false, &plain)
    }) else {
        return Vec::new();
    };
    let Some(arms) = arms else {
        return Vec::new();
    };
    if !arms.is_empty()
        && !arms
            .iter()
            .any(|arm| arm.iter().any(|l| !matches!(l, logic::Lit::Other)))
    {
        return Vec::new();
    }
    vec![(source.alias.clone(), logic::Clause { arms })]
}

/// Whether `n` calls a routine whose value is not the row's: an aggregate
/// or window function — whose arguments are other rows' values, or whose
/// result reads past this one — or a call the typing did not resolve, so
/// that nothing says what it is. A qual saying something of such a call's
/// result says nothing of the row's columns the call reads
/// (`max(x) < 0` is not `x < 0`).
fn non_row_call(n: &ast::Node, trust: &TrustedNodes, snapshot: &PgCatalog) -> bool {
    ast::Node::nodes(n).any(|(node, _)| {
        let typedpg_pg_query::NodeRef::FuncCall(f) = node else {
            return false;
        };
        if f.over.is_some()
            || f.agg_star
            || f.agg_distinct
            || f.agg_within_group
            || !f.agg_order.is_empty()
            || f.agg_filter.is_some()
        {
            return true;
        }
        match trust.call(f.location) {
            Some(proc) => snapshot
                .pg_proc
                .get(&proc)
                .is_none_or(|p| p.prokind != crate::pg_catalog::ProKind::Function),
            None => true,
        }
    })
}

/// `read`, run with the context a qual over `source`'s columns is read in:
/// its columns' types, composites and what its calls resolved to (`trust`),
/// as the entry's CHECK constraints are read (`checks::RelationChecks`).
/// `None` when the entry doesn't scan a relation.
fn one_entry_cx<R>(
    source: &crate::scope::TableSource,
    trust: &TrustedNodes,
    snapshot: &PgCatalog,
    read: impl FnOnce(&logic::Cx<'_>) -> R,
) -> Option<R> {
    let relid = source.relid?;
    let attrs = snapshot.attributes_of(relid);
    let is_composite = |name: &str| {
        attrs
            .iter()
            .find(|a| a.attname == name)
            .is_none_or(|a| crate::coerce::is_complex(a.atttypid, snapshot))
    };
    let column_type = |name: &str| attrs.iter().find(|a| a.attname == name).map(|a| a.atttypid);
    let subjects = RefCell::new(HashMap::new());
    let cx = logic::Cx {
        is_composite: &is_composite,
        column_type: &column_type,
        name_of: None,
        grounds: None,
        snapshot,
        trust,
        subjects: &subjects,
        env: None,
        depth: 0,
        exact: true,
    };
    Some(read(&cx))
}

/// The one FROM entry of this level every column reference of `n` names a
/// column of, when it scans a relation.
///
/// A reference that doesn't resolve, resolves to a whole row or to a system
/// column, or names another level's entry says `n` is not one entry's — as
/// does a sublink, whose columns belong to its own level. The scan's own
/// columns are the names the reference gives it, which is what the entry's
/// CHECK constraints are read over (an entry an alias list renamed its
/// columns of registers no constraints, so no clause about it is ever
/// read).
fn one_relation_source<'s>(
    n: &ast::Node,
    scope: &'s Scope,
) -> Option<&'s crate::scope::TableSource> {
    match relation_sources(n, scope)?.as_slice() {
        [source] => Some(*source),
        _ => None,
    }
}

/// Whether `n` holds in more than one way: an `OR`, a `NOT` (of an `AND`,
/// or of anything — it negates what it reads), a `CASE`, or an
/// `IS [NOT] TRUE / FALSE / UNKNOWN` test of one.
fn disjunctive(n: &ast::Node) -> bool {
    match n {
        ast::Node::BoolExpr(b) => b.boolop != ast::BoolExprType::AndExpr,
        ast::Node::CaseExpr(_) | ast::Node::BooleanTest(_) => true,
        _ => false,
    }
}

/// The FROM entries of this level every column reference of `n` names a
/// column of, when each scans a relation (see `one_relation_source`);
/// `None` when one doesn't resolve, names a whole row, a system column or
/// another level's, or `n` has a sublink. Empty when `n` reads no column.
fn relation_sources<'s>(
    n: &ast::Node,
    scope: &'s Scope,
) -> Option<Vec<&'s crate::scope::TableSource>> {
    let mut found: Vec<&crate::scope::TableSource> = Vec::new();
    for (node, _) in n.nodes() {
        if matches!(node, typedpg_pg_query::NodeRef::SubLink(_)) {
            return None;
        }
        let typedpg_pg_query::NodeRef::ColumnRef(c) = node else {
            continue;
        };
        let (source, _) = own_column(c, scope)?;
        // A plain scan of a relation's rows: not a whole-row copy another
        // name reaches (a rule's OLD / NEW), nor one that may be absent.
        if !(matches!(source.kind, crate::scope::SourceKind::Relation)
            && source.relid.is_some()
            && !source.table_only
            && !source.null_row)
        {
            return None;
        }
        if !found.iter().any(|s| std::ptr::eq(*s, source)) {
            found.push(source);
        }
    }
    Some(found)
}

/// The own-level FROM entry column `c` names, with its name in the entry —
/// `None` for a whole row, a system column, or anything else.
fn own_column<'s>(
    c: &ast::ColumnRef,
    scope: &'s Scope,
) -> Option<(&'s crate::scope::TableSource, String)> {
    if c.fields
        .iter()
        .any(|f| matches!(f.as_ref(), Some(ast::Node::AStar(_))))
    {
        return None;
    }
    let parts = crate::expr::extract_string_fields(&c.fields);
    let Ok(col) = scope.resolve_column_names(&parts, None)? else {
        return None;
    };
    let source = scope
        .sources
        .iter()
        .find(|s| s.columns.iter().any(|c| std::ptr::eq(c, col)))?;
    Some((source, col.name.clone()))
}

/// `read`, run with the context a conjunct over the columns of `sources`
/// is read in: each column named `alias\u{4}column` ([`joint_name`], see
/// [`logic::Cx::name_of`]), its type and composite-ness from the relation
/// it scans. `None` when one of the entries doesn't scan a relation.
fn joint_cx<R>(
    sources: &[&crate::scope::TableSource],
    scope: &Scope,
    trust: &TrustedNodes,
    snapshot: &PgCatalog,
    read: impl FnOnce(&logic::Cx<'_>) -> R,
) -> Option<R> {
    let entries: Vec<(&str, &[crate::pg_catalog::PgAttribute])> = sources
        .iter()
        .map(|s| Some((s.alias.as_str(), snapshot.attributes_of(s.relid?))))
        .collect::<Option<_>>()?;
    let is_composite = |name: &str| {
        joint_attribute(&entries, name)
            .is_none_or(|a| crate::coerce::is_complex(a.atttypid, snapshot))
    };
    let column_type = |name: &str| joint_attribute(&entries, name).map(|a| a.atttypid);
    // Every column reference of the conjunct resolves to one of its
    // entries (see `relation_sources`): the reading names it so.
    let name_of = |c: &ast::ColumnRef| -> Option<String> {
        let (source, column) = own_column(c, scope)?;
        sources
            .iter()
            .any(|s| std::ptr::eq(*s, source))
            .then(|| joint_name(&source.alias, &column))
    };
    let subjects = RefCell::new(HashMap::new());
    let cx = logic::Cx {
        is_composite: &is_composite,
        column_type: &column_type,
        name_of: Some(&name_of),
        grounds: None,
        snapshot,
        trust,
        subjects: &subjects,
        env: None,
        depth: 0,
        exact: true,
    };
    Some(read(&cx))
}

/// The relation attribute a joint reading's name (`alias\u{4}column`) gives.
fn joint_attribute<'a>(
    entries: &[(&str, &'a [crate::pg_catalog::PgAttribute])],
    name: &str,
) -> Option<&'a crate::pg_catalog::PgAttribute> {
    let (alias, column) = joint_split(name)?;
    let (_, attrs) = entries.iter().find(|(a, _)| *a == alias)?;
    attrs.iter().find(|a| a.attname == column)
}

/// For the lint's `redundant_null_check`: record, for each `IS [NOT] NULL`
/// test that is a top-level `AND` argument of `qual` — a `WHERE`, `JOIN …
/// ON` or `HAVING`, where a NULL condition drops the row as FALSE does —
/// whether the other arguments being TRUE prove its argument non-NULL. Then
/// a row whose argument is NULL is dropped by them whatever the test says:
/// an `IS NOT NULL` test changes nothing, and an `IS NULL` one makes the
/// condition never TRUE. The other `IS [NOT] NULL` tests are no proof
/// (`x IS NOT NULL AND x IS NOT NULL`: each would settle the other, and
/// removing both changes the rows).
pub(crate) fn note_settled_null_tests(
    qual: &ast::Node,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) {
    fn conjuncts<'n>(n: &'n ast::Node, out: &mut Vec<&'n ast::Node>) {
        match n {
            ast::Node::BoolExpr(b) if b.boolop == ast::BoolExprType::AndExpr => {
                for arg in b.args.iter().flatten() {
                    conjuncts(arg, out);
                }
            }
            n => out.push(n),
        }
    }
    if !crate::pg_catalog::collecting_column_ref_bindings() {
        return;
    }
    let mut all = Vec::new();
    conjuncts(qual, &mut all);
    for (i, c) in all.iter().enumerate() {
        let ast::Node::NullTest(t) = c else {
            continue;
        };
        let Some(arg) = t.arg.as_ref() else {
            continue;
        };
        let proof = all
            .iter()
            .enumerate()
            .filter(|(j, o)| *j != i && !matches!(o, ast::Node::NullTest(_)))
            .fold(Facts::default(), |acc, (_, o)| {
                acc.union(nonnullable(Some(o), true, scope, log, snapshot))
            });
        let settled = plain_column(arg, scope).is_some_and(|(col, _)| proof.columns.contains(&col))
            || (exprs::reusable(Some(arg), scope, snapshot)
                && proof.exprs.contains(&exprs::key(Some(arg))));
        crate::pg_catalog::note_null_test_settled(t.location, settled);
    }
}

fn is_and_or(n: Option<&ast::Node>) -> bool {
    matches!(n, Some(ast::Node::BoolExpr(b))
        if b.boolop != ast::BoolExprType::NotExpr)
}

/// The columns of `node` that, replaced by NULL, make it evaluate to a
/// value `excluded` says it doesn't have (see [`subst`]).
fn substituted(
    node: Option<&ast::Node>,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
    excluded: impl Fn(&subst::Val) -> bool,
) -> Facts {
    let mut out = Facts::default();
    for col in subst::candidate_columns(node, scope) {
        let s = subst::Subst {
            null: &col,
            scope,
            log,
            snapshot,
        };
        if excluded(&s.eval(node)) {
            out = out.union(Facts::column(&col.0, &col.1));
        }
    }
    out
}

/// What `l IS [NOT] DISTINCT FROM r` being known to say `distinct` (or
/// not) proves; it is never NULL. `x IS DISTINCT FROM NULL` is `x IS NOT
/// NULL` (PG's parser rewrites it so — as a scalar test, even for a
/// composite `x`); not distinct from NULL, `x` is NULL. Not distinct from
/// a non-NULL value, `x` is non-NULL.
fn distinct_facts(
    e: &ast::AExpr,
    distinct: bool,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) -> Facts {
    if e.lexpr.is_none() || e.rexpr.is_none() {
        return Facts::default();
    }
    let (l, r) = (&e.lexpr, &e.rexpr);
    // A NULL constant once folded (`NULL::int`, a CASE with no branch
    // left): `eval_const_expressions` makes `x IS DISTINCT FROM NULL` the
    // NullTest `x IS NOT NULL`.
    let is_null = |n: Option<&ast::Node>| {
        n.is_some()
            && crate::expr::plan_fold::fold(n, snapshot) == crate::expr::plan_fold::Folded::Null
    };
    let walk = |n: Option<&ast::Node>| nonnullable(n, false, scope, log, snapshot);
    let other = if is_null(r.as_ref()) {
        Some(l)
    } else if is_null(l.as_ref()) {
        Some(r)
    } else {
        None
    };
    match other {
        Some(x) if distinct => walk(x.as_ref()),
        Some(x) => match scalar_column(x.as_ref(), scope, snapshot) {
            Some(col) => Facts::null(col),
            None => Facts::default(),
        },
        None if distinct => Facts::default(),
        None => {
            let mut f = Facts::default();
            if log.is_strict(e.location, StrictNode::DistinctRightNonNull) {
                f = f.union(walk(l.as_ref()));
            }
            if log.is_strict(e.location, StrictNode::DistinctLeftNonNull) {
                f = f.union(walk(r.as_ref()));
            }
            f
        }
    }
}

/// A row constructor's fields, unless one expands into several (`t.*`,
/// `(x).*`): then they don't pair up with the other side's.
fn plain_row_fields(n: Option<&ast::Node>) -> Option<&[Option<ast::Node>]> {
    let Some(ast::Node::RowExpr(r)) = n else {
        return None;
    };
    let star = |f: Option<&ast::Node>| match f {
        Some(ast::Node::ColumnRef(c)) => c
            .fields
            .iter()
            .any(|f| matches!(f.as_ref(), Some(ast::Node::AStar(_)))),
        Some(ast::Node::AIndirection(i)) => i
            .indirection
            .iter()
            .any(|f| matches!(f.as_ref(), Some(ast::Node::AStar(_)))),
        _ => false,
    };
    (!r.args.iter().any(|n| star(n.as_ref()))).then_some(r.args.as_slice())
}

/// `e` of `NOT (NOT e)`.
fn double_negated(b: &ast::BoolExpr) -> Option<Option<&ast::Node>> {
    match b.args.as_slice() {
        [Some(ast::Node::BoolExpr(inner))]
            if b.boolop == ast::BoolExprType::NotExpr
                && inner.boolop == ast::BoolExprType::NotExpr =>
        {
            match inner.args.as_slice() {
                [e] => Some(e.as_ref()),
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_row(n: Option<&ast::Node>) -> bool {
    matches!(n, Some(ast::Node::RowExpr(_)))
}

fn nonnullable_node(
    node: Option<&ast::Node>,
    top_level: bool,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) -> Facts {
    let walk = |n: Option<&ast::Node>, top: bool| nonnullable(n, top, scope, log, snapshot);
    let walk_opt = |n: Option<&ast::Node>, top: bool| n.map(|_| walk(n, top)).unwrap_or_default();
    let Some(inner) = node else {
        return Facts::default();
    };
    match inner {
        ast::Node::ColumnRef(c) => {
            let mut f = column_ref_facts(c, scope);
            // A boolean column TRUE at the top level: `done` is `done = true`.
            if top_level && let Some((col, _)) = plain_column(inner, scope) {
                f.equals.insert(col, Literal::boolean(true));
            }
            f
        }
        ast::Node::BoolExpr(b) => match b.boolop {
            // At the top level every conjunct must be TRUE. Below it an
            // AND of a NULL and a FALSE is FALSE, so only what every arm
            // proves holds — as for OR at any level.
            ast::BoolExprType::AndExpr if top_level => b
                .args
                .iter()
                .fold(Facts::default(), |acc, a| acc.union(walk(a.as_ref(), true))),
            // `eval_const_expressions` first drops an AND argument folding
            // to TRUE and an OR one folding to FALSE
            // (`simplify_and_arguments` / `simplify_or_arguments`) — in a
            // qual, an OR one folding to NULL too (`canonicalize_qual`).
            ast::BoolExprType::AndExpr | ast::BoolExprType::OrExpr => {
                let or = b.boolop == ast::BoolExprType::OrExpr;
                let dropped = |a: Option<&ast::Node>| {
                    let folded = if top_level {
                        crate::expr::plan_fold::fold_qual(a, snapshot)
                    } else {
                        crate::expr::plan_fold::fold(a, snapshot)
                    };
                    folded == crate::expr::plan_fold::Folded::Bool(!or)
                };
                intersection(
                    b.args.iter().map(Option::as_ref).filter(|a| !dropped(*a)),
                    |a| walk(a, top_level),
                )
            }
            // `NOT (NOT e)` is `e` (`negate_clause`, as the planner folds the
            // expressions, before `reduce_outer_joins`): `NOT (x NOT IN
            // (SELECT …))` is `x IN (SELECT …)`, strict in `x` at the top.
            ast::BoolExprType::NotExpr if double_negated(b).is_some() => {
                walk(double_negated(b).flatten(), top_level)
            }
            // NOT is strict. At the top level `NOT e` TRUE also means `e`
            // FALSE, so not TRUE: `NOT (x IS NULL)` proves `x`.
            ast::BoolExprType::NotExpr => b.args.iter().fold(Facts::default(), |acc, a| {
                let mut below = walk(a.as_ref(), false);
                if top_level && let Some((col, _)) = a.as_ref().and_then(|a| plain_column(a, scope))
                {
                    below.equals.insert(col, Literal::boolean(false));
                }
                if top_level {
                    acc.union(below).union(nonnullable_unless_true(
                        a.as_ref(),
                        scope,
                        log,
                        snapshot,
                    ))
                } else {
                    acc.union(below)
                }
            }),
        },
        ast::Node::AExpr(e) => {
            use ast::AExprKind as K;
            if top_level && let Some(f) = null_count_facts(e, scope, log) {
                return f;
            }
            match e.kind {
                K::AexprDistinct if top_level => {
                    return distinct_facts(e, true, scope, log, snapshot);
                }
                K::AexprNotDistinct if top_level => {
                    return distinct_facts(e, false, scope, log, snapshot);
                }
                _ => {}
            }
            if !log.is_strict(e.location, StrictNode::Op) {
                return Facts::default();
            }
            let op = crate::expr::extract_string_fields(&e.name).join(".");
            match e.kind {
                // `(a, b) = (1, 2)` is `a = 1 AND b = 2` and `(a, b) <> (1,
                // 2)` `a <> 1 OR b <> 2` (make_row_comparison_op): at the
                // top level. Below it a FALSE pair hides a NULL one. An
                // ordering comparison is NULL when its first pair is (the
                // row comparison stops at the first NULL pair).
                K::AexprOp if is_row(e.lexpr.as_ref()) && is_row(e.rexpr.as_ref()) => {
                    let (Some(l), Some(r)) = (
                        plain_row_fields(e.lexpr.as_ref()),
                        plain_row_fields(e.rexpr.as_ref()),
                    ) else {
                        return Facts::default();
                    };
                    if !top_level || l.len() != r.len() {
                        return Facts::default();
                    }
                    let pair = |(a, b): (Option<&ast::Node>, Option<&ast::Node>)| {
                        walk(a, false).union(walk(b, false))
                    };
                    match op.as_str() {
                        "=" => l
                            .iter()
                            .map(Option::as_ref)
                            .zip(r.iter().map(Option::as_ref))
                            .fold(Facts::default(), |acc, p| acc.union(pair(p))),
                        "<>" => {
                            let mut acc: Option<Facts> = None;
                            for p in l
                                .iter()
                                .map(Option::as_ref)
                                .zip(r.iter().map(Option::as_ref))
                            {
                                let f = pair(p);
                                acc = Some(match acc {
                                    None => f,
                                    Some(a) => a.intersect(&f),
                                });
                            }
                            acc.unwrap_or_default()
                        }
                        "<" | "<=" | ">" | ">=" => l
                            .iter()
                            .map(Option::as_ref)
                            .zip(r.iter().map(Option::as_ref))
                            .next()
                            .map(pair)
                            .unwrap_or_default(),
                        _ => Facts::default(),
                    }
                }
                // `(a, b) IN ((1, 2), (5, -5))`: an OR of row equalities,
                // each needing every field of the left row non-NULL.
                K::AexprIn if is_row(e.lexpr.as_ref()) => {
                    let items_are_rows = matches!(
                        e.rexpr.as_ref(),
                        Some(ast::Node::List(l))
                            if !l.items.is_empty()
                                && l.items.iter().all(|i| plain_row_fields(i.as_ref()).is_some())
                    );
                    match plain_row_fields(e.lexpr.as_ref()) {
                        Some(fields) if top_level && op == "=" && items_are_rows => {
                            fields.iter().fold(Facts::default(), |acc, a| {
                                acc.union(walk(a.as_ref(), false))
                            })
                        }
                        _ => Facts::default(),
                    }
                }
                K::AexprOp => {
                    let strict =
                        walk_opt(e.lexpr.as_ref(), false).union(walk_opt(e.rexpr.as_ref(), false));
                    if top_level {
                        strict
                            .union(comparison_facts(e, scope, log, snapshot))
                            .union(equivalence_facts(e, scope, log, snapshot))
                            .union(param_facts(e, scope, log, snapshot))
                    } else {
                        strict
                    }
                }
                K::AexprLike | K::AexprIlike | K::AexprSimilar => {
                    walk_opt(e.lexpr.as_ref(), false).union(walk_opt(e.rexpr.as_ref(), false))
                }
                // `x IN (…)` is `x = ANY(ARRAY[…])` or an OR of `x = item`
                // (NOT IN: `<> ALL` over a non-empty array, or an AND of
                // `x <> item`), BETWEEN an AND / OR of comparisons on `x`:
                // all strict in `x` at any level.
                K::AexprIn if top_level => walk_opt(e.lexpr.as_ref(), false)
                    .union(comparison_facts(e, scope, log, snapshot)),
                K::AexprBetween if top_level => {
                    walk_opt(e.lexpr.as_ref(), false).union(between_facts(e, scope, log, snapshot))
                }
                K::AexprIn
                | K::AexprBetween
                | K::AexprNotBetween
                | K::AexprBetweenSym
                | K::AexprNotBetweenSym => walk_opt(e.lexpr.as_ref(), false),
                // `is_strict_saop(expr, falseOK)`: `x op ANY(array)` is NULL
                // or FALSE when an input is NULL, enough at the top level.
                // `ALL` over an empty array is TRUE whatever `x` is (over
                // one known to have an element, see `nonempty_array_facts`).
                K::AexprOpAny if top_level => walk_opt(e.lexpr.as_ref(), false)
                    .union(walk_opt(e.rexpr.as_ref(), false))
                    .union(comparison_facts(e, scope, log, snapshot)),
                K::AexprOpAll if top_level => comparison_facts(e, scope, log, snapshot)
                    .union(nonempty_array_facts(e, scope, log, snapshot)),
                K::AexprOpAny | K::AexprOpAll => nonempty_array_facts(e, scope, log, snapshot),
                _ => Facts::default(),
            }
        }
        ast::Node::FuncCall(f) => {
            if !log.is_strict(f.location, StrictNode::Func) {
                return Facts::default();
            }
            f.args.iter().fold(Facts::default(), |acc, a| {
                acc.union(walk(a.as_ref(), false))
            })
        }
        ast::Node::NamedArgExpr(na) => walk_opt(na.arg.as_ref(), top_level),
        // What `eval_const_expressions` folds a CASE or a COALESCE to,
        // before `reduce_outer_joins` reads the qual.
        ast::Node::CaseExpr(c) => match folded_case(c, snapshot) {
            Some(n) => walk(Some(n), top_level),
            None => Facts::default(),
        },
        ast::Node::CoalesceExpr(c) => match folded_coalesce(c, snapshot) {
            Some(n) => walk(Some(n), top_level),
            None => Facts::default(),
        },
        ast::Node::TypeCast(tc) => {
            if !log.is_strict(tc.location, StrictNode::Cast) {
                return Facts::default();
            }
            walk_opt(tc.arg.as_ref(), false)
        }
        ast::Node::CollateClause(c) => walk_opt(c.arg.as_ref(), top_level),
        ast::Node::AIndirection(i) => match crate::expr::whole_row_field_column(i, scope) {
            // A field of a FROM entry's whole row is its column.
            Some(column) => walk(Some(&column), top_level),
            // A field or an element of a NULL value is NULL.
            None => walk_opt(i.arg.as_ref(), false),
        },
        ast::Node::NullTest(t) if top_level && t.nulltesttype == ast::NullTestType::IsNotNull => {
            let Some(arg) = t.arg.as_ref() else {
                return Facts::default();
            };
            match arg {
                // `ROW(a, b) IS NOT NULL`: every field is non-NULL.
                ast::Node::RowExpr(r) => r.args.iter().fold(Facts::default(), |acc, a| {
                    acc.union(walk(a.as_ref(), false))
                }),
                // `t IS NOT NULL` over a whole-row reference: so is every
                // column of `t`.
                _ => match whole_row_source(arg, scope) {
                    Some(src) => src
                        .visible_columns()
                        .fold(Facts::rel(&src.alias), |acc, c| {
                            acc.union(Facts::column(&src.alias, &c.name))
                        }),
                    None => {
                        let mut f = walk(t.arg.as_ref(), false);
                        f.exprs.extend(composite_field_keys(arg, scope, snapshot));
                        f
                    }
                },
            }
        }
        // `x IS NULL` TRUE: `x` is NULL (a composite can be a row of NULLs).
        ast::Node::NullTest(t) if top_level && t.nulltesttype == ast::NullTestType::IsNull => {
            match scalar_column(t.arg.as_ref(), scope, snapshot) {
                Some(col) => Facts::null(col),
                None => Facts::default(),
            }
        }
        // `EXISTS (SELECT …)`: what the subquery's WHERE proves of this
        // level's columns, for the rows it returns (a semi-join's quals).
        ast::Node::SubLink(sub)
            if top_level && sub.sub_link_type == ast::SubLinkType::ExistsSublink =>
        {
            log.correlated(sub.location)
        }
        // `x IN (SELECT …)` / `x op ANY (SELECT …)`: like `op ANY(array)`;
        // and, for `k IN (SELECT k FROM t … FOR UPDATE)` over a key of the
        // same table, what the subquery's WHERE proves of the row (noted
        // by `expr::sublink`).
        ast::Node::SubLink(sub) if top_level => {
            let tested = if log.is_strict(sub.location, StrictNode::Sublink) {
                match sub.testexpr.as_ref() {
                    Some(t) => match t {
                        ast::Node::RowExpr(r) => r.args.iter().fold(Facts::default(), |acc, a| {
                            acc.union(walk(a.as_ref(), false))
                        }),
                        _ => walk(sub.testexpr.as_ref(), false),
                    },
                    None => Facts::default(),
                }
            } else {
                Facts::default()
            };
            tested.union(log.correlated(sub.location))
        }
        // Boolean tests that are not TRUE for a NULL input.
        ast::Node::BooleanTest(t)
            if top_level
                && matches!(
                    t.booltesttype,
                    ast::BoolTestType::IsTrue
                        | ast::BoolTestType::IsFalse
                        | ast::BoolTestType::IsNotUnknown
                ) =>
        {
            walk_opt(t.arg.as_ref(), false)
        }
        _ => Facts::default(),
    }
}

/// The branch a CASE folds to when its WHENs fold to constants
/// (`eval_const_expressions`: a WHEN folding to FALSE or NULL is dropped,
/// one folding to TRUE ends the CASE with its result — unless a WHEN
/// before it stays), its ELSE when every WHEN is dropped. `None` when it
/// stays a CASE, or folds to the NULL of a missing ELSE.
fn folded_case<'a>(c: &'a ast::CaseExpr, snapshot: &PgCatalog) -> Option<&'a ast::Node> {
    use crate::expr::plan_fold::{self, Folded};
    let test = c.arg.as_ref().map(|a| plan_fold::fold(Some(a), snapshot));
    for w in &c.args {
        let Some(ast::Node::CaseWhen(w)) = w.as_ref() else {
            return None;
        };
        match plan_fold::case_when(test, w.expr.as_ref(), snapshot) {
            Folded::Bool(false) | Folded::Null => {}
            Folded::Bool(true) => return w.result.as_ref(),
            Folded::Const | Folded::Var => return None,
        }
    }
    c.defresult.as_ref()
}

/// The one argument a COALESCE folds to once `eval_const_expressions`
/// dropped its NULL constants. `None` when it stays a COALESCE (or folds
/// to a constant).
fn folded_coalesce<'a>(c: &'a ast::CoalesceExpr, snapshot: &PgCatalog) -> Option<&'a ast::Node> {
    use crate::expr::plan_fold::{self, Folded};
    let mut left = c
        .args
        .iter()
        .filter(|a| plan_fold::fold(a.as_ref(), snapshot) != Folded::Null);
    match (left.next(), left.next()) {
        (Some(only), None) if plan_fold::fold(only.as_ref(), snapshot) == Folded::Var => {
            only.as_ref()
        }
        _ => None,
    }
}

/// What `node` *not* being TRUE (FALSE or NULL) proves non-NULL — a CASE
/// branch after `WHEN node`. Only tests that never yield NULL say
/// anything: `x IS NULL` not TRUE is `x` non-NULL, while `x > 0` not TRUE
/// may well be `x` NULL.
pub(crate) fn nonnullable_unless_true(
    node: Option<&ast::Node>,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) -> Facts {
    if disabled() {
        return Facts::default();
    }
    let mut facts = unless_true_node(node, scope, log, snapshot);
    // Not TRUE: so is every column it would be TRUE for, were it NULL.
    if !is_and_or(node) {
        facts = facts.union(substituted(node, scope, log, snapshot, |v| {
            *v == subst::Val::Bool(true)
        }));
    }
    // These facts hold where the node is *not* TRUE (a CASE branch after
    // it): a clause is read as a qual's ways to be TRUE, so none is kept.
    facts.clauses.clear();
    facts
}

/// What `node` *not* being FALSE (TRUE or NULL) proves non-NULL — an AND
/// operand after it: a test that is never NULL is then TRUE.
pub(crate) fn nonnullable_unless_false(
    node: Option<&ast::Node>,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) -> Facts {
    if disabled() {
        return Facts::default();
    }
    let mut facts = match node {
        Some(ast::Node::NullTest(_) | ast::Node::BooleanTest(_)) => {
            nonnullable(node, true, scope, log, snapshot)
        }
        Some(ast::Node::AExpr(e))
            if matches!(
                e.kind,
                ast::AExprKind::AexprDistinct | ast::AExprKind::AexprNotDistinct
            ) =>
        {
            nonnullable(node, true, scope, log, snapshot)
        }
        Some(ast::Node::BoolExpr(b)) => match b.boolop {
            // Not FALSE: no arm is FALSE.
            ast::BoolExprType::AndExpr => b.args.iter().fold(Facts::default(), |acc, a| {
                acc.union(nonnullable_unless_false(a.as_ref(), scope, log, snapshot))
            }),
            // Not FALSE: some arm isn't.
            ast::BoolExprType::OrExpr => intersection(b.args.iter().map(Option::as_ref), |a| {
                nonnullable_unless_false(a, scope, log, snapshot)
            }),
            // `NOT e` not FALSE: `e` not TRUE.
            ast::BoolExprType::NotExpr => match b.args.as_slice() {
                [e] => nonnullable_unless_true(e.as_ref(), scope, log, snapshot),
                _ => Facts::default(),
            },
        },
        // A comparison with constants not FALSE: what it says holds of its
        // column unless that is NULL (`kind = 'a'` not FALSE: `kind` is
        // NULL or `'a'`).
        // An `IN` list or `= ANY` array holding a NULL is never FALSE (NULL
        // where no other item matches): not FALSE, it says nothing.
        Some(ast::Node::AExpr(e)) if null_item(e, scope, snapshot) => Facts::default(),
        Some(ast::Node::ColumnRef(_) | ast::Node::AExpr(_)) => {
            match value_pred(node, scope, log, snapshot) {
                Some((col, p)) => Facts::pred(col, p),
                None => Facts::default(),
            }
        }
        _ => Facts::default(),
    };
    if !is_and_or(node) {
        facts = facts.union(substituted(node, scope, log, snapshot, |v| {
            *v == subst::Val::Bool(false)
        }));
    }
    // These facts hold where the node is *not* FALSE: a clause is read as a
    // qual's ways to be TRUE, so none is kept.
    facts.clauses.clear();
    facts
}

/// Whether `IN` list or `op ANY` / `op ALL` array `e` holds a NULL item
/// (which [`column_pred`] leaves out of an `IN` / `ANY`: it never makes the
/// test TRUE, only keeps it from being FALSE).
fn null_item(e: &ast::AExpr, scope: &Scope, snapshot: &PgCatalog) -> bool {
    use ast::AExprKind as K;
    match e.kind {
        K::AexprIn => matches!(e.rexpr.as_ref(), Some(ast::Node::List(l))
            if l.items.iter().any(|i| matches!(i, Some(ast::Node::AConst(c)) if c.isnull))),
        K::AexprOpAny | K::AexprOpAll => {
            let Some((_, t)) = e
                .lexpr
                .as_ref()
                .and_then(|l| compared_column(l, scope, snapshot))
            else {
                return false;
            };
            array_constants(e.rexpr.as_ref(), t, false, snapshot).is_none()
                && array_constants(e.rexpr.as_ref(), t, true, snapshot).is_some()
        }
        _ => false,
    }
}

fn unless_true_node(
    node: Option<&ast::Node>,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) -> Facts {
    let Some(inner) = node else {
        return Facts::default();
    };
    match inner {
        // Never NULL: not TRUE is FALSE.
        ast::Node::AExpr(e) if e.kind == ast::AExprKind::AexprDistinct => {
            distinct_facts(e, false, scope, log, snapshot)
        }
        ast::Node::AExpr(e) if e.kind == ast::AExprKind::AexprNotDistinct => {
            distinct_facts(e, true, scope, log, snapshot)
        }
        // `x IS NOT NULL` not TRUE: `x` is NULL.
        ast::Node::NullTest(t) if t.nulltesttype == ast::NullTestType::IsNotNull => {
            match scalar_column(t.arg.as_ref(), scope, snapshot) {
                Some(col) => Facts::null(col),
                None => Facts::default(),
            }
        }
        ast::Node::NullTest(t) if t.nulltesttype == ast::NullTestType::IsNull => {
            match t.arg.as_ref() {
                // Some field of the row is non-NULL — which one is unknown.
                Some(ast::Node::RowExpr(_)) => Facts::default(),
                // A whole row that isn't NULL may still hold NULL columns:
                // only the entry itself is present.
                Some(a) => match whole_row_source(a, scope) {
                    Some(src) => Facts::rel(&src.alias),
                    None => nonnullable(t.arg.as_ref(), false, scope, log, snapshot),
                },
                None => Facts::default(),
            }
        }
        ast::Node::BooleanTest(t) => {
            if t.arg.is_none() {
                return Facts::default();
            }
            let arg = &t.arg;
            match t.booltesttype {
                // Not (NOT TRUE): TRUE.
                ast::BoolTestType::IsNotTrue => {
                    nonnullable(arg.as_ref(), true, scope, log, snapshot)
                }
                // Not UNKNOWN / not (NOT FALSE), i.e. FALSE: non-NULL.
                ast::BoolTestType::IsUnknown | ast::BoolTestType::IsNotFalse => {
                    nonnullable(arg.as_ref(), false, scope, log, snapshot)
                }
                _ => Facts::default(),
            }
        }
        ast::Node::BoolExpr(b) => match b.boolop {
            // Not TRUE: no arm is TRUE.
            ast::BoolExprType::OrExpr => b.args.iter().fold(Facts::default(), |acc, a| {
                acc.union(nonnullable_unless_true(a.as_ref(), scope, log, snapshot))
            }),
            // Not TRUE: some arm isn't.
            ast::BoolExprType::AndExpr => intersection(b.args.iter().map(Option::as_ref), |a| {
                nonnullable_unless_true(a, scope, log, snapshot)
            }),
            // `NOT e` not TRUE: `e` not FALSE.
            ast::BoolExprType::NotExpr => match b.args.as_slice() {
                [e] => {
                    let f = nonnullable_unless_false(e.as_ref(), scope, log, snapshot);
                    if matches!(e, Some(ast::Node::AExpr(x)) if null_item(x, scope, snapshot)) {
                        return f;
                    }
                    // `NOT e` not TRUE: `e` not FALSE, so what `e` says
                    // holds of its column unless that is NULL.
                    match value_pred(e.as_ref(), scope, log, snapshot) {
                        Some((col, p)) => f.union(Facts::pred(col, p)),
                        None => f,
                    }
                }
                _ => Facts::default(),
            },
        },
        // A comparison with constants not TRUE: a non-NULL column fails it
        // (`kind = 'a'` not TRUE, `kind` is NULL or isn't `'a'`).
        ast::Node::ColumnRef(_) | ast::Node::AExpr(_) => {
            match value_pred(node, scope, log, snapshot) {
                Some((col, p)) => Facts::pred(col, p.negated()),
                None => Facts::default(),
            }
        }
        _ => Facts::default(),
    }
}

/// What a comparison of a column with constants ([`column_pred`]), or a
/// boolean column used as a condition (`done`: `done = true`), says of the
/// column's value when it is TRUE — and, for a non-NULL column, its
/// negation when it isn't.
fn value_pred(
    n: Option<&ast::Node>,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) -> Option<(Col, ValPred)> {
    match n? {
        n @ ast::Node::ColumnRef(_) => {
            let (col, t) = plain_column(n, scope)?;
            (snapshot.unwrap_domain(t) == crate::pg_catalog::oid::BOOL)
                .then(|| (col, ValPred::In(vec![Literal::boolean(true)])))
        }
        // The operator resolved (and, being strict, is one of the
        // comparison operators `column_pred` reads).
        ast::Node::AExpr(e) if log.is_strict(e.location, StrictNode::Op) => {
            column_pred(e, scope, log, snapshot)
        }
        _ => None,
    }
}

/// `(x).f` for every field `f` of composite column `x`: what `x IS NOT
/// NULL` proves (a row-wise test, TRUE only when every field is non-NULL:
/// `ExecEvalRowNullInt`).
fn composite_field_keys(arg: &ast::Node, scope: &Scope, snapshot: &PgCatalog) -> Vec<String> {
    let Some((_, ty)) = plain_column(arg, scope) else {
        return Vec::new();
    };
    let Some(relid) = snapshot
        .get_type(snapshot.unwrap_domain(ty))
        .filter(|t| t.typtype == crate::pg_catalog::TypType::Composite)
        .and_then(|t| t.typrelid)
    else {
        return Vec::new();
    };
    snapshot
        .attributes_of(relid)
        .iter()
        .map(|a| {
            exprs::key(
                Some(ast::Node::AIndirection(NodeBox::new(ast::AIndirection {
                    arg: Some(arg.clone()),
                    indirection: vec![Some(ast::Node::String(NodeBox::new(ast::String {
                        sval: a.attname.clone(),
                    })))],
                })))
                .as_ref(),
            )
        })
        .collect()
}

/// The FROM entry a bare `t` / `t.*` reference names as a whole row.
fn whole_row_source<'s>(n: &ast::Node, scope: &'s Scope) -> Option<&'s crate::scope::TableSource> {
    let ast::Node::ColumnRef(c) = n else {
        return None;
    };
    let parts = crate::expr::extract_string_fields(&c.fields);
    let star = c
        .fields
        .iter()
        .any(|f| matches!(f.as_ref(), Some(ast::Node::AStar(_))));
    match (parts.as_slice(), star) {
        ([.., t], true) => scope.find_source(t),
        ([name], false)
            if matches!(
                scope.resolve_column(None, name, None),
                Err(crate::error::AnalyzeError::UndefinedColumn(_))
            ) =>
        {
            scope.find_source(name)
        }
        _ => None,
    }
}

/// A column reference proves its own column non-NULL (a whole-row one,
/// its entry).
fn column_ref_facts(c: &ast::ColumnRef, scope: &Scope) -> Facts {
    let star = c
        .fields
        .iter()
        .any(|f| matches!(f.as_ref(), Some(ast::Node::AStar(_))));
    let parts = crate::expr::extract_string_fields(&c.fields);
    if star {
        return match parts.last() {
            Some(t) => scope
                .find_source(t)
                .map(|s| Facts::rel(&s.alias))
                .unwrap_or_default(),
            None => Facts::default(),
        };
    }
    match scope.resolve_column_names(&parts, None) {
        Some(Ok(col)) => Facts::column(&col.table_alias, &col.name),
        Some(Err(crate::error::AnalyzeError::UndefinedColumn(_))) if parts.len() == 1 => scope
            .find_source(&parts[0])
            .map(|s| Facts::rel(&s.alias))
            .unwrap_or_default(),
        _ => Facts::default(),
    }
}

/// The column a plain, non-composite column reference names (for a
/// composite `x`, `x IS NULL` also holds for a row of NULLs).
fn scalar_column(n: Option<&ast::Node>, scope: &Scope, snapshot: &PgCatalog) -> Option<Col> {
    let col = identity_cast_column(n?, scope, snapshot)?;
    (!crate::coerce::is_complex(col.1, snapshot) && col.1 != crate::pg_catalog::oid::RECORD)
        .then_some(col.0)
}

/// The column a plain column reference names, with its type.
pub(crate) fn plain_column(n: &ast::Node, scope: &Scope) -> Option<(Col, crate::oid::PgTypeOid)> {
    // A field of a FROM entry's whole row is its column.
    if let ast::Node::AIndirection(i) = n {
        return plain_column(&crate::expr::whole_row_field_column(i, scope)?, scope);
    }
    let ast::Node::ColumnRef(c) = n else {
        return None;
    };
    if c.fields
        .iter()
        .any(|f| matches!(f.as_ref(), Some(ast::Node::AStar(_))))
    {
        return None;
    }
    let parts = crate::expr::extract_string_fields(&c.fields);
    let col = scope.resolve_column_names(&parts, None)?.ok()?;
    Some(((col.table_alias.clone(), col.name.clone()), col.type_oid))
}

/// A bare constant operand.
pub(crate) fn literal(n: Option<&ast::Node>) -> Option<Literal> {
    use typedpg_pg_query::ast::AConstValue;
    match n? {
        ast::Node::AConst(c) if !c.isnull => match c.val.as_ref()? {
            AConstValue::Integer(i) => Some(Literal {
                text: i.ival.to_string(),
                kind: LitKind::Integer,
            }),
            AConstValue::String(s) => Some(Literal {
                text: s.sval.clone(),
                kind: LitKind::String,
            }),
            AConstValue::Boolean(b) => Some(Literal::boolean(b.boolval)),
            AConstValue::Float(f) => Some(Literal {
                text: f.fval.clone(),
                kind: LitKind::Numeric,
            }),
            _ => None,
        },
        _ => None,
    }
}

/// A constant compared with a column of type `column_type`: a bare
/// literal, or one cast to exactly the column's type. Not one cast to
/// another type, nor under a COLLATE: the comparison would then be
/// another type's or collation's (`'A'::citext`, a nondeterministic
/// collation make `'A'` equal `'a'`), and its equality says nothing a
/// CHECK on the column can use. Nor one cast with a type modifier
/// ([`cast_target`]): `'abc'::varchar(2)` is `'ab'`. A cast of a numeric
/// or boolean literal to the type it already has is the bare literal:
/// `coerce_type` hands the constant back, so `5::int` is `5`.
pub(crate) fn literal_for(
    n: Option<&ast::Node>,
    column_type: crate::oid::PgTypeOid,
    snapshot: &PgCatalog,
) -> Option<Literal> {
    match n? {
        ast::Node::TypeCast(tc) => {
            let target = cast_target(tc, snapshot)?;
            // A cast of a cast to the same type adds no node:
            // `('2020-01-01'::timestamptz)::timestamptz`.
            if let Some(inner @ ast::Node::TypeCast(itc)) = tc.arg.as_ref()
                && cast_target(itc, snapshot) == Some(target)
            {
                return literal_for(Some(inner), column_type, snapshot);
            }
            let no_op = match tc.arg.as_ref() {
                Some(ast::Node::AConst(c)) => {
                    crate::expr::literals::infer_a_const(c).is_ok_and(|t| {
                        t.type_oid == target && t.type_oid != crate::pg_catalog::oid::UNKNOWN
                    })
                }
                _ => false,
            };
            (target == column_type || no_op)
                .then(|| literal(tc.arg.as_ref()))
                .flatten()
        }
        _ => literal(n),
    }
}

/// The type an explicit cast converts to, when the conversion keeps a
/// constant's value as written: `None` when it applies a type modifier —
/// written (`varchar(2)`, `numeric(1,-1)`, `char` — which is `char(1)`) or
/// a domain's (`CREATE DOMAIN d AS varchar(2)`) — which may truncate,
/// round or pad the value.
pub(crate) fn cast_target(
    tc: &ast::TypeCast,
    snapshot: &PgCatalog,
) -> Option<crate::oid::PgTypeOid> {
    let type_name = tc.type_name.as_ref()?;
    if !type_name.typmods.is_empty() {
        return None;
    }
    let target = crate::ddl::util::resolve_type_name(type_name, snapshot)?;
    // An array of a domain with a modifier applies it to each element.
    let elem = snapshot
        .pg_type
        .get(&target)
        .and_then(|t| t.typelem)
        .unwrap_or(target);
    (snapshot.effective_typmod(target, None).is_none()
        && snapshot.effective_typmod(elem, None).is_none())
    .then_some(target)
}

/// The type an explicit cast converts to — a domain read as its base type
/// — and the type modifier it applies: written (`varchar(2)`) or the
/// domain's. `None` for a cast to an array or a type not found.
pub(crate) fn cast_target_typmod(
    tc: &ast::TypeCast,
    snapshot: &PgCatalog,
) -> Option<(crate::oid::PgTypeOid, Option<i32>)> {
    let type_name = tc.type_name.as_ref()?;
    if !type_name.array_bounds.is_empty() {
        return None;
    }
    let target = crate::ddl::util::resolve_type_name(type_name, snapshot)?;
    let typmod = if type_name.typmods.is_empty() {
        snapshot.effective_typmod(target, None)
    } else {
        crate::typmod::encode(snapshot, target, type_name).ok()?
    };
    Some((snapshot.unwrap_domain(target), typmod))
}

/// `col op constant` (either way round), `col IN (…)`, `col op ANY (…)`
/// and `col op ALL (…)` over constants, TRUE: what it says of the column
/// (equal to a constant, one or none of several, ordered against one) —
/// or, over an array of other elements, what [`element_preds`] says.
fn comparison_facts(e: &ast::AExpr, scope: &Scope, log: &StrictLog, snapshot: &PgCatalog) -> Facts {
    let (c, preds) = match column_pred(e, scope, log, snapshot) {
        Some((c, p)) => (c, vec![p]),
        None => match element_preds(e, scope, log, snapshot) {
            Some(found) => found,
            None => return Facts::default(),
        },
    };
    let mut f = Facts::default();
    for p in preds {
        if let ValPred::In(vs) = &p
            && let [v] = vs.as_slice()
        {
            f.equals.insert(c.clone(), v.clone());
        }
        f.preds.push((c.clone(), p));
    }
    f
}

/// `c op ANY (arr)` TRUE over an array whose elements are known
/// ([`StrictLog::note_array_elements`]: `ARRAY[kind]`, a column of an
/// array of a domain, …) but are not constants: `c` is equal, or ordered
/// against, one of them. `= ANY` leaves `c` what every element is (its
/// values and bounds), `< ANY` / `<= ANY` below the elements' upper bound,
/// `> ANY` / `>= ANY` above their lower bound. Only for a column whose
/// values compare with the elements as they are: of one type (domains
/// read as their base type), both integers, or both `text` / `varchar`.
/// Nothing of `op ALL` (TRUE over an empty array whatever `c` is), nor
/// read under a negation: `c` equal to no element says nothing of what
/// the elements may be.
fn element_preds(
    e: &ast::AExpr,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) -> Option<(Col, Vec<ValPred>)> {
    use crate::pg_catalog::oid;
    if e.kind != ast::AExprKind::AexprOpAny || !log.trusts(e.location, StrictNode::BuiltinCompare) {
        return None;
    }
    let (c, t) = plain_column(e.lexpr.as_ref()?, scope)?;
    let elems = log.array_elements(e.location)?;
    let (ct, et) = (
        snapshot.unwrap_domain(t),
        snapshot.unwrap_domain(elems.elem_type),
    );
    let int = |t| [oid::INT2, oid::INT4, oid::INT8].contains(&t);
    let string = |t| [oid::TEXT, oid::VARCHAR].contains(&t);
    if !(ct == et || (int(ct) && int(et)) || (string(ct) && string(et))) {
        return None;
    }
    let r = &elems.refine;
    // The elements' bounds: `(bound, inclusive)`.
    let (lo, hi) = if int(et) {
        let b = r.int_bounds().unwrap_or_default();
        let lit = |v: i128| {
            (
                Literal {
                    text: v.to_string(),
                    kind: LitKind::Integer,
                },
                true,
            )
        };
        (b.lo.map(lit), b.hi.map(lit))
    } else if let Some(kind) = crate::refine_bounds::OrdKind::of(et, snapshot)
        && let Some(b) = r.bounds.filter(|b| b.kind == kind)
    {
        let lit = |b: crate::refine_bounds::OrdBound| (Literal::point(kind, b.point), b.inclusive);
        (b.lo.map(lit), b.hi.map(lit))
    } else {
        (None, None)
    };
    let below = |(v, inclusive): (Literal, bool)| {
        ValPred::Cmp(if inclusive { CmpOp::Le } else { CmpOp::Lt }, v)
    };
    let above = |(v, inclusive): (Literal, bool)| {
        ValPred::Cmp(if inclusive { CmpOp::Ge } else { CmpOp::Gt }, v)
    };
    let op = crate::expr::extract_string_fields(&e.name).join(".");
    let mut preds = Vec::new();
    match op.as_str() {
        "=" => {
            // (The collation was deterministic: see `ArrayElements`.)
            let kind = match crate::refine::Exact::of(elems.elem_type, None, snapshot) {
                Some(crate::refine::Exact::Int) => Some(LitKind::Integer),
                Some(crate::refine::Exact::Bool) => Some(LitKind::Boolean),
                Some(crate::refine::Exact::Text) => Some(LitKind::String),
                None => None,
            };
            if let (Some(vs), Some(kind)) = (&r.values, kind) {
                preds.push(ValPred::In(
                    vs.iter()
                        .map(|v| Literal {
                            text: v.clone(),
                            kind,
                        })
                        .collect(),
                ));
            }
            preds.extend(lo.map(above));
            preds.extend(hi.map(below));
        }
        // Below some element: below their upper bound (strictly, for `<`).
        "<" => preds.extend(hi.map(|(v, _)| ValPred::Cmp(CmpOp::Lt, v))),
        "<=" => preds.extend(hi.map(below)),
        ">" => preds.extend(lo.map(|(v, _)| ValPred::Cmp(CmpOp::Gt, v))),
        ">=" => preds.extend(lo.map(above)),
        _ => {}
    }
    (!preds.is_empty()).then_some((c, preds))
}

/// `x op ANY / ALL (arr)` non-NULL over an array that surely has an
/// element (of a non-array `x`, or a strict cast of one): `x op e` is
/// strict, so `x` is non-NULL — `is_strict_saop` over a non-empty array
/// constant. (Over an empty array
/// ANY is FALSE and ALL TRUE even for a NULL `x`.)
fn nonempty_array_facts(
    e: &ast::AExpr,
    scope: &Scope,
    log: &StrictLog,
    snapshot: &PgCatalog,
) -> Facts {
    // The column, or a strict cast of it to a scalar type (`x::numeric`):
    // NULL when the column is.
    let column = |n: &ast::Node| match n {
        ast::Node::TypeCast(tc) if log.is_strict(tc.location, StrictNode::Cast) => {
            let (c, _) = plain_column(tc.arg.as_ref()?, scope)?;
            let target = crate::ddl::util::resolve_type_name(tc.type_name.as_ref()?, snapshot)?;
            Some((c, target))
        }
        n => plain_column(n, scope),
    };
    let Some((c, t)) = e.lexpr.as_ref().and_then(column) else {
        return Facts::default();
    };
    if crate::expr::array_element_type(snapshot, t).is_some()
        || !array_nonempty(e.rexpr.as_ref(), scope, snapshot)
    {
        return Facts::default();
    }
    Facts::column(&c.0, &c.1)
}

/// Whether the array of scalars `n` (an `ARRAY[…]` or an array literal,
/// cast or not) surely has an element. `ARRAY[ARRAY[]::int[]]` has none,
/// nor may `ARRAY[a]` over an array `a`: only constants that are no
/// arrays (cast to a scalar type or not) and columns of a scalar type count
/// as elements of a constructor.
fn array_nonempty(n: Option<&ast::Node>, scope: &Scope, snapshot: &PgCatalog) -> bool {
    use typedpg_pg_query::ast::AConstValue;
    match n {
        Some(ast::Node::AArrayExpr(a)) => {
            let scalar = |i: &Option<ast::Node>| match i {
                // A constant cast to a scalar type (`'2024-01-01'::date`):
                // an element, folded to a constant.
                Some(ast::Node::TypeCast(tc)) if matches!(tc.arg.as_ref(), Some(ast::Node::AConst(c)) if !c.isnull) => {
                    tc.type_name
                        .as_ref()
                        .and_then(|name| crate::ddl::util::resolve_type_name(name, snapshot))
                        .is_some_and(|t| crate::expr::array_element_type(snapshot, t).is_none())
                }
                Some(ast::Node::AConst(c)) if !c.isnull => match c.val.as_ref() {
                    Some(
                        AConstValue::Integer(_) | AConstValue::Float(_) | AConstValue::Boolean(_),
                    ) => true,
                    // A string beside only constants is an element, not an
                    // array literal of a sub-array.
                    Some(AConstValue::String(_)) => a
                        .elements
                        .iter()
                        .all(|i| matches!(i, Some(ast::Node::AConst(_)))),
                    _ => false,
                },
                Some(n @ ast::Node::AArrayExpr(_)) => array_nonempty(Some(n), scope, snapshot),
                // A column of a scalar type: an element (with one, the
                // constructor isn't a multidimensional one, whose elements
                // are all arrays).
                Some(n @ (ast::Node::ColumnRef(_) | ast::Node::AIndirection(_))) => {
                    plain_column(n, scope).is_some_and(|(_, t)| {
                        crate::expr::array_element_type(snapshot, t).is_none()
                    })
                }
                _ => false,
            };
            a.elements.iter().any(scalar)
        }
        Some(ast::Node::TypeCast(tc)) => array_nonempty(tc.arg.as_ref(), scope, snapshot),
        Some(ast::Node::AConst(c)) if !c.isnull => match c.val.as_ref() {
            Some(AConstValue::String(s)) => {
                crate::array_input::array_dimensions(&s.sval, b',').is_some_and(|d| !d.is_empty())
            }
            _ => false,
        },
        _ => false,
    }
}

/// `a.x = b.y` over two plain columns, TRUE: each is the other's value
/// (both ways, see [`Facts::same`]) — when the `=` is the built-in one
/// (`trust`), the columns are of one type (domains read as their base
/// type) or both integers (`int2`, `int4`, `int8`: compared exactly) or
/// both `text` / `varchar` (`texteq`; not `char(n)`, whose `bpchar = text`
/// compares the value with its padding trimmed), and
/// equal values of the type are the same value wherever a column's
/// predicates read it: not under a nondeterministic collation (`'a'` equal
/// to `'A'`) on either column. Values of other types are compared by the
/// [`checks::Space`] of the column read, which knows its type's equality
/// (`numeric` `1` and `1.0`: only bounds, never a value set). Not a
/// column compared with a parameter or an expression.
fn equivalence_facts(
    e: &ast::AExpr,
    scope: &Scope,
    trust: &dyn Trust,
    snapshot: &PgCatalog,
) -> Facts {
    use crate::pg_catalog::oid;
    let mut f = Facts::default();
    if e.kind != ast::AExprKind::AexprOp
        || !trust.trusts(e.location, StrictNode::BuiltinCompare)
        || crate::expr::extract_string_fields(&e.name).join(".") != "="
    {
        return f;
    }
    let column = |n: Option<&ast::Node>| {
        let (col, t) = plain_column(n?, scope)?;
        let collation = scope
            .resolve_column(Some(&col.0), &col.1, None)
            .ok()
            .and_then(|c| c.collation);
        Some((col, snapshot.unwrap_domain(t), collation))
    };
    let (Some((a, ta, ca)), Some((b, tb, cb))) =
        (column(e.lexpr.as_ref()), column(e.rexpr.as_ref()))
    else {
        return f;
    };
    let int = |t| [oid::INT2, oid::INT4, oid::INT8].contains(&t);
    let string = |t| [oid::TEXT, oid::VARCHAR].contains(&t);
    if a == b
        || !(ta == tb || (int(ta) && int(tb)) || (string(ta) && string(tb)))
        || !crate::refine::deterministic(ca, snapshot)
        || !crate::refine::deterministic(cb, snapshot)
    {
        return f;
    }
    f.same.push((a.clone(), b.clone()));
    f.same.push((b, a));
    f
}

/// `col = $n` (either way round) over a column ([`compared_column`]) and a
/// bare query parameter, TRUE: the column is the parameter's value — one
/// value for the whole execution (see [`Facts::params`]) — when the `=`
/// is the built-in one and neither side is converted lossily on the way
/// to it ([`StrictNode::ExactEquality`]: not an `int8` column compared as
/// `float8`).
fn param_facts(e: &ast::AExpr, scope: &Scope, log: &StrictLog, snapshot: &PgCatalog) -> Facts {
    let mut f = Facts::default();
    if e.kind != ast::AExprKind::AexprOp
        || !log.trusts(e.location, StrictNode::BuiltinCompare)
        || !log.trusts(e.location, StrictNode::ExactEquality)
        || crate::expr::extract_string_fields(&e.name).join(".") != "="
    {
        return f;
    }
    let (Some(l), Some(r)) = (e.lexpr.as_ref(), e.rexpr.as_ref()) else {
        return f;
    };
    let (column, param) = match (l, r) {
        (_, ast::Node::ParamRef(p)) => (l, p),
        (ast::Node::ParamRef(p), _) => (r, p),
        _ => return f,
    };
    if let Some((c, _)) = compared_column(column, scope, snapshot) {
        f.params.insert(c, param.number);
    }
    f
}

/// `col BETWEEN a AND b` over constants, TRUE: `col >= a AND col <= b`
/// (when both comparisons are the built-in ones).
fn between_facts(e: &ast::AExpr, scope: &Scope, log: &StrictLog, snapshot: &PgCatalog) -> Facts {
    let (Some(l), Some(r)) = (e.lexpr.as_ref(), e.rexpr.as_ref()) else {
        return Facts::default();
    };
    if !log.trusts(e.location, StrictNode::BuiltinCompare) {
        return Facts::default();
    }
    let (Some((c, t)), ast::Node::List(list)) = (compared_column(l, scope, snapshot), r) else {
        return Facts::default();
    };
    let bound = |i: usize| {
        list.items
            .get(i)
            .and_then(|n| literal_for(n.as_ref(), t, snapshot))
    };
    let (Some(a), Some(b)) = (bound(0), bound(1)) else {
        return Facts::default();
    };
    Facts::pred(c.clone(), ValPred::Cmp(CmpOp::Ge, a))
        .union(Facts::pred(c, ValPred::Cmp(CmpOp::Le, b)))
}

/// A plain column ([`plain_column`]), or one cast to the type and typmod
/// it already has: coerce_type adds no node for that cast, so
/// `name::text = 'x'` compares `name` itself. Or such a column first in a
/// `COALESCE` (or the `CASE WHEN x IS NULL THEN … ELSE x END` it
/// abbreviates) whose other arguments are constants of its type: where the
/// column is non-NULL, the `COALESCE` is the column, so what a comparison
/// says of the `COALESCE` holds of the column's non-NULL values — all a
/// [`ValPred`] claims (`COALESCE(n, 0) = 5` leaves a non-NULL `n` equal
/// to 5; a NULL `n` is not described).
pub(crate) fn compared_column(
    n: &ast::Node,
    scope: &Scope,
    snapshot: &PgCatalog,
) -> Option<(Col, crate::oid::PgTypeOid)> {
    if let ast::Node::CoalesceExpr(c) = n {
        let (first, rest) = c.args.split_first()?;
        let (col, t) = compared_column(first.as_ref()?, scope, snapshot)?;
        return rest
            .iter()
            .all(|arg| literal_for(arg.as_ref(), t, snapshot).is_some())
            .then_some((col, t));
    }
    // The same written as `CASE WHEN x IS NULL THEN c ELSE x END`.
    if let ast::Node::CaseExpr(case) = n
        && case.arg.is_none()
        && let [Some(ast::Node::CaseWhen(when))] = case.args.as_slice()
        && let Some(ast::Node::NullTest(test)) = when.expr.as_ref()
        && test.nulltesttype == ast::NullTestType::IsNull
    {
        let tested = identity_cast_column(test.arg.as_ref()?, scope, snapshot)?;
        let (col, t) = identity_cast_column(case.defresult.as_ref()?, scope, snapshot)?;
        return (tested.0 == col && literal_for(when.result.as_ref(), t, snapshot).is_some())
            .then_some((col, t));
    }
    identity_cast_column(n, scope, snapshot)
}

/// A plain column ([`plain_column`]), or one under casts to the type and
/// typmod it already has (`(x::int8)::int8` of an `int8`): coerce_type adds
/// no node for those, so the value is the column's, NULL exactly when it is.
fn identity_cast_column(
    n: &ast::Node,
    scope: &Scope,
    snapshot: &PgCatalog,
) -> Option<(Col, crate::oid::PgTypeOid)> {
    let ast::Node::TypeCast(tc) = n else {
        return plain_column(n, scope);
    };
    let (col, t) = identity_cast_column(tc.arg.as_ref()?, scope, snapshot)?;
    let type_name = tc.type_name.as_ref()?;
    let target = crate::ddl::util::resolve_type_name(type_name, snapshot)?;
    let written = if type_name.typmods.is_empty() {
        None
    } else {
        crate::typmod::encode(snapshot, target, type_name).ok()?
    };
    let typmod = scope
        .resolve_column(Some(&col.0), &col.1, None)
        .ok()?
        .typmod;
    (target == t && written.filter(|m| *m >= 0) == typmod.filter(|m| *m >= 0)).then_some((col, t))
}

/// What a comparison of a plain column with constants, TRUE, says of the
/// column's value ([`literal_for`] says which constants qualify): `c = v`,
/// `c <> v`, `c < v` (and `v > c`), `c IN (…)`, `c NOT IN (…)`,
/// `c op ANY (…)` and `c op ALL (…)` over an `ARRAY[…]` of constants or
/// an array literal (`'{a,b}'`). A NULL in an IN list or an `ANY` array
/// never makes it TRUE and is dropped; one in a NOT IN list or an `ALL`
/// array makes it never TRUE, and nothing is said. Only for the built-in
/// comparisons (`trust` says which the expression resolved to): a
/// user-defined `=` may hold for values that differ.
pub(crate) fn column_pred(
    e: &ast::AExpr,
    scope: &Scope,
    trust: &dyn Trust,
    snapshot: &PgCatalog,
) -> Option<(Col, ValPred)> {
    use ast::AExprKind as K;
    if !trust.trusts(e.location, StrictNode::BuiltinCompare) {
        return None;
    }
    let op = crate::expr::extract_string_fields(&e.name).join(".");
    let (l, r) = (e.lexpr.as_ref()?, e.rexpr.as_ref()?);
    match e.kind {
        K::AexprOp => {
            let (c, v, flipped) = match (
                compared_column(l, scope, snapshot),
                compared_column(r, scope, snapshot),
            ) {
                (Some((c, t)), None) => (c, literal_for(e.rexpr.as_ref(), t, snapshot)?, false),
                (None, Some((c, t))) => (c, literal_for(e.lexpr.as_ref(), t, snapshot)?, true),
                _ => return None,
            };
            let p = match op.as_str() {
                "=" => ValPred::In(vec![v]),
                "<>" => ValPred::NotIn(vec![v]),
                other => {
                    let cmp = CmpOp::parse(other)?;
                    ValPred::Cmp(if flipped { cmp.flipped() } else { cmp }, v)
                }
            };
            Some((c, p))
        }
        K::AexprIn => {
            let (c, t) = compared_column(l, scope, snapshot)?;
            let ast::Node::List(list) = r else {
                return None;
            };
            let positive = match op.as_str() {
                "=" => true,
                "<>" => false,
                _ => return None,
            };
            let vs = constants(list.items.iter().map(Option::as_ref), t, positive, snapshot)?;
            Some((
                c,
                if positive {
                    ValPred::In(vs)
                } else {
                    ValPred::NotIn(vs)
                },
            ))
        }
        // `c op ANY (arr)` is an OR of `c op v` over the array's non-NULL
        // elements (a NULL one is never TRUE: TRUE exactly when some other
        // element makes it so); `c op ALL (arr)` the AND of them, when no
        // element is NULL. An empty array makes ANY FALSE and ALL TRUE, as
        // an empty OR and an empty AND are.
        kind @ (K::AexprOpAny | K::AexprOpAll) => {
            let (c, t) = compared_column(l, scope, snapshot)?;
            let any = kind == K::AexprOpAny;
            let cmp = match op.as_str() {
                "=" | "<>" => None,
                other => Some(CmpOp::parse(other)?),
            };
            let one = |v: Literal| match cmp {
                Some(cmp) => ValPred::Cmp(cmp, v),
                None if op == "=" => ValPred::In(vec![v]),
                None => ValPred::NotIn(vec![v]),
            };
            let vs = array_constants(e.rexpr.as_ref(), t, any, snapshot)?;
            let p = match (any, op.as_str()) {
                (true, "=") => ValPred::In(vs),
                (false, "<>") => ValPred::NotIn(vs),
                _ => {
                    let mut ps: Vec<ValPred> = vs.into_iter().map(one).collect();
                    match ps.len() {
                        1 => ps.pop()?,
                        n if any && n > MAX_ARMS => return None,
                        _ if any => ValPred::AnyOf(ps.into_iter().map(|p| vec![p]).collect()),
                        _ => ValPred::AnyOf(vec![ps]),
                    }
                }
            };
            Some((c, p))
        }
        _ => None,
    }
}

/// The constants of an IN list or an array, for a column of type `t`
/// (NULLs dropped when `drop_nulls`, else refused).
pub(crate) fn constants<'n>(
    items: impl Iterator<Item = Option<&'n ast::Node>>,
    t: crate::oid::PgTypeOid,
    drop_nulls: bool,
    snapshot: &PgCatalog,
) -> Option<Vec<Literal>> {
    let mut out = Vec::new();
    for i in items {
        if let Some(ast::Node::AConst(c)) = i
            && c.isnull
        {
            if drop_nulls {
                continue;
            }
            return None;
        }
        let v = literal_for(i, t, snapshot)?;
        if !out.contains(&v) {
            out.push(v);
        }
    }
    Some(out)
}

/// The elements of `ARRAY[…]` over constants, or of an array literal
/// (`'{a,b}'`, bare or cast to the array type of the column's type),
/// compared with a column of type `t`. An array literal is read as
/// `array_in` reads it (quotes, escapes, nesting, explicit bounds, the
/// type's delimiter), each element as the string constant its input
/// function gets; `None` when it doesn't parse.
/// The element type of an `ARRAY[…]` of typed constants all of one type
/// (`ARRAY[0, 1]` is `integer`); `None` for anything else.
fn array_expr_type(a: &ast::AArrayExpr) -> Option<crate::oid::PgTypeOid> {
    let mut types = a.elements.iter().map(|e| match e {
        Some(ast::Node::AConst(c)) if !c.isnull => crate::expr::literals::infer_a_const(c)
            .ok()
            .map(|t| t.type_oid)
            .filter(|t| *t != crate::pg_catalog::oid::UNKNOWN),
        _ => None,
    });
    let first = types.next()??;
    types.all(|t| t == Some(first)).then_some(first)
}

pub(crate) fn array_constants(
    n: Option<&ast::Node>,
    t: crate::oid::PgTypeOid,
    drop_nulls: bool,
    snapshot: &PgCatalog,
) -> Option<Vec<Literal>> {
    use typedpg_pg_query::ast::AConstValue;
    match n? {
        ast::Node::AArrayExpr(a) => constants(
            a.elements.iter().map(Option::as_ref),
            t,
            drop_nulls,
            snapshot,
        ),
        ast::Node::TypeCast(tc) => {
            let target = cast_target(tc, snapshot)?;
            let array_of = |elem: crate::oid::PgTypeOid| {
                snapshot.pg_type.get(&elem).and_then(|ty| ty.typarray) == Some(target)
            };
            match tc.arg.as_ref()? {
                ast::Node::AConst(_) if array_of(t) => {
                    array_constants(tc.arg.as_ref(), t, drop_nulls, snapshot)
                }
                // `ARRAY[…]::t[]` coerces each element to `t`; a cast to the
                // array type the constructor already has (`ARRAY[0]::int[]`)
                // adds no node.
                ast::Node::AArrayExpr(a)
                    if array_of(t) || array_expr_type(a).is_some_and(array_of) =>
                {
                    array_constants(tc.arg.as_ref(), t, drop_nulls, snapshot)
                }
                _ => None,
            }
        }
        ast::Node::AConst(c) if !c.isnull => {
            let Some(AConstValue::String(s)) = c.val.as_ref() else {
                return None;
            };
            // `array_in`'s walk: each element de-quoted and de-escaped, as
            // the element type's input function gets it — what the same
            // text written as a string constant of that type is.
            let delim = crate::literal_input::array_delimiter(t, snapshot)?;
            let mut out = Vec::new();
            let mut null = false;
            crate::array_input::parse_array(&s.sval, delim, &mut |e| {
                match e {
                    None => null = true,
                    Some(text) => {
                        let v = Literal {
                            text: text.to_owned(),
                            kind: LitKind::String,
                        };
                        if !out.contains(&v) {
                            out.push(v);
                        }
                    }
                }
                Ok(())
            })
            .ok()?;
            (drop_nulls || !null).then_some(out)
        }
        _ => None,
    }
}

/// How many of `num_nonnulls(args)` / `num_nulls(args)` a comparison with
/// an integer constant allows non-NULL: `(at least, at most)` — when the
/// call is `pg_catalog`'s (`trust` says what it resolved to) and so is
/// the comparison.
pub(crate) fn null_count_bounds<'e>(
    e: &'e ast::AExpr,
    trust: &dyn Trust,
) -> Option<(&'e [Option<ast::Node>], i64, i64)> {
    if !trust.trusts(e.location, StrictNode::BuiltinCompare) {
        return None;
    }
    let op = crate::expr::extract_string_fields(&e.name).join(".");
    let (l, r) = (e.lexpr.as_ref()?, e.rexpr.as_ref()?);
    // `f(args) op n` or `n op f(args)` (flipped).
    let (call, n, op) = match (l, literal(e.rexpr.as_ref())) {
        (ast::Node::FuncCall(fc), Some(v)) if v.is_integer() => {
            (fc, v.text.parse::<i64>().ok()?, op)
        }
        _ => match (r, literal(e.lexpr.as_ref())) {
            (ast::Node::FuncCall(fc), Some(v)) if v.is_integer() => {
                let flipped = match op.as_str() {
                    "<" => ">",
                    ">" => "<",
                    "<=" => ">=",
                    ">=" => "<=",
                    other => other,
                };
                (fc, v.text.parse::<i64>().ok()?, flipped.to_owned())
            }
            _ => return None,
        },
    };
    let name = crate::expr::extract_string_fields(&call.funcname);
    let counts_nonnulls = match name
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["num_nonnulls"] | ["pg_catalog", "num_nonnulls"] => true,
        ["num_nulls"] | ["pg_catalog", "num_nulls"] => false,
        _ => return None,
    };
    if call.func_variadic
        || call.agg_filter.is_some()
        || call.over.is_some()
        || !trust.trusts(call.location, StrictNode::NullCount)
    {
        return None;
    }
    let m = call.args.len() as i64;
    // Bounds on the function's value.
    let (lo, hi) = match op.as_str() {
        "=" => (n, n),
        ">=" => (n, m),
        ">" => (n + 1, m),
        "<=" => (0, n),
        "<" => (0, n - 1),
        _ => return None,
    };
    let (lo, hi) = if counts_nonnulls {
        (lo, hi)
    } else {
        (m - hi, m - lo)
    };
    Some((call.args.as_slice(), lo.max(0), hi.min(m)))
}

/// `num_nonnulls(a, b) > 0` and kin over plain columns: at least one of
/// them non-NULL — or every one, when all must be.
fn null_count_facts(e: &ast::AExpr, scope: &Scope, log: &StrictLog) -> Option<Facts> {
    let (args, at_least, _) = null_count_bounds(e, log)?;
    let cols: Option<BTreeSet<Col>> = args
        .iter()
        .map(|a| {
            a.as_ref()
                .and_then(|a| plain_column(a, scope))
                .map(|(c, _)| c)
        })
        .collect();
    let cols = cols?;
    if at_least <= 0 {
        return Some(Facts::default());
    }
    if at_least as usize >= args.len() {
        return Some(cols.iter().fold(Facts::default(), |acc, (a, c)| {
            acc.union(Facts::column(a, c))
        }));
    }
    Some(Facts::disjunction(cols))
}
