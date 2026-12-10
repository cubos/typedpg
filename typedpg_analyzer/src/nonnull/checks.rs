//! A table's CHECK constraints as knowledge about its rows.
//!
//! Every row of a table satisfies its CHECK constraints: each one is TRUE
//! or NULL — *not FALSE* — for it. A constraint is assumed to hold as
//! declared, `NOT VALID` included (only `NOT ENFORCED` ones are skipped):
//! what the schema states is taken to be true of the data. So are the
//! constraints PG implies: a partition's bound (`get_qual_from_partbound`:
//! a range key is never NULL, a list key is one of its values) and a
//! `MATCH FULL` foreign key's all-or-nothing NULLs.
//!
//! "Not FALSE" alone proves little about a strict test (`CHECK (x > 0)`
//! holds for a NULL `x`), but a test that is never NULL — `x IS NOT NULL`,
//! `num_nonnulls(a, b) = 1` — is TRUE when not FALSE. With what a query
//! knows of a row (its WHERE says `kind = 'a'`), alternatives of a
//! constraint get *refuted*, and what is left of them is proven:
//!
//! ```sql
//! CHECK (kind <> 'a' OR a_id IS NOT NULL)   -- with WHERE kind = 'a'
//! CHECK ((kind = 'a' AND a_id IS NOT NULL) OR (kind = 'b' AND b_id IS NOT NULL))
//! CHECK (num_nonnulls(a_id, b_id) = 1)      -- coalesce(a_id, b_id) is NOT NULL
//! CHECK ((kind = 'a') = (a_id IS NOT NULL)) -- an iff
//! ```
//!
//! Each top-level conjunct of a constraint is read as an OR of AND-arms of
//! literals ([`Lit`]); a conjunct not FALSE has an arm none of whose
//! literals is FALSE. A sub-expression is read either as "not FALSE" or as
//! "not TRUE" (under a NOT, on the ELSE side of a CASE, either side of a
//! boolean `=`), so NOT never needs a literal of its own. Where the exact
//! reading isn't a DNF of literals (a WHEN being TRUE), a weaker one —
//! allowing more rows — stands in for it. When one arm is left, its
//! never-NULL literals are TRUE; when several are, at least one of their
//! never-NULL literals is. A conjunct left with one arm is also knowledge
//! the others are refuted with (`CHECK (kind IN ('a', 'b'))`), and a
//! column known to hold one of a few values is split into those cases.
//!
//! A comparison (and a `num_nulls` call) is read only when it resolved to
//! the built-in one when the constraint was created — as PG keeps it, by
//! OID (see [`crate::ddl::tables::check_inherit::CheckDef::cook`]): an
//! exact-signature `=` of a user's on an enum or a domain says nothing of
//! the values it compares.
//!
//! A boolean leaf the reading can't take apart — an operator or a type out
//! of what is read, a comparison of two columns — is an opaque [`Lit::Atom`]
//! by its text (source locations dropped): the reading records what it says
//! of the leaf's truth value (not FALSE, not TRUE, TRUE or FALSE), another
//! constraint writing the same expression agrees on it, and what is known of
//! one refutes a literal requiring its opposite. Only a leaf that gives the
//! same value every time it is evaluated (`exprs::deterministic`) is one.
//! A reading that half-reads a construct (`payload ? 'x'` on an array, whose
//! key check neither the object's field nor its JSON type tells) keeps its
//! arms and pins the atom on each of them: every arm is a way for the leaf
//! to have the truth value the reading names.
//!
//! [`RelationChecks::check_implied_by`] asks whether the enforced CHECKs of
//! one catalog's relation weakly imply a constraint of another's: the old
//! checks read as clauses, the new conjunct negated and read exactly (the
//! arms in which it is FALSE), and whether any row satisfies all of them.
//! A column whose type or collation changed between the catalogs is not
//! reasoned about.

use std::collections::{BTreeSet, HashMap, HashSet};

use typedpg_pg_query::NodeBox;
use typedpg_pg_query::ast;

use super::{CmpOp, Col, Facts, LitKind, Literal, StrictNode, Trust, TrustedNodes, ValPred};
use crate::oid::{PgClassOid, PgTypeOid};
use crate::pg_catalog::PgCatalog;

/// One literal of a constraint, over the table's column names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Lit {
    /// `c IS NOT NULL` (never NULL).
    NotNull(String),
    /// `c IS NULL` (never NULL).
    IsNull(String),
    /// A comparison of `c` with constants, not FALSE: `c` is NULL or its
    /// value satisfies the [`ValPred`].
    Val(String, ValPred),
    /// At least one of the columns is non-NULL (`num_nonnulls(…) >= 1`;
    /// never NULL).
    SomeNonNull(BTreeSet<String>),
    /// Every column is non-NULL (`num_nulls(…) = 0`; never NULL).
    AllNonNull(BTreeSet<String>),
    /// A boolean expression the reading can't take apart (`message !~
    /// '[[:cntrl:]]'`), by its text (see [`opaque`]), with what the reading
    /// says of its truth value. It is never NULL itself, and says nothing
    /// of any column.
    Atom { key: String, truth: Truth },
    /// Anything else: never refuted, proves nothing.
    Other,
}

/// What a reading says of an opaque atom's boolean value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Truth {
    /// Not FALSE: TRUE or NULL.
    NotFalse,
    /// Not TRUE: FALSE or NULL.
    NotTrue,
    /// TRUE exactly.
    True,
    /// FALSE exactly.
    False,
}

impl Truth {
    /// The values of `{TRUE, FALSE, NULL}` it admits, as [`TruthSet`] bits.
    fn mask(self) -> u8 {
        match self {
            Truth::NotFalse => TruthSet::TRUE | TruthSet::NULL,
            Truth::NotTrue => TruthSet::FALSE | TruthSet::NULL,
            Truth::True => TruthSet::TRUE,
            Truth::False => TruthSet::FALSE,
        }
    }
}

/// The truth values of an opaque atom that a row may still have, as far as
/// what is known of it goes: a set of `{TRUE, FALSE, NULL}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TruthSet(u8);

impl TruthSet {
    const TRUE: u8 = 1;
    const FALSE: u8 = 2;
    const NULL: u8 = 4;
    /// Nothing is known of it.
    const ALL: TruthSet = TruthSet(TruthSet::TRUE | TruthSet::FALSE | TruthSet::NULL);

    fn of(truth: Truth) -> TruthSet {
        TruthSet(truth.mask())
    }

    fn intersect(self, other: TruthSet) -> TruthSet {
        TruthSet(self.0 & other.0)
    }

    fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Whether it leaves no value `truth` admits.
    fn contradicts(self, truth: Truth) -> bool {
        self.0 & truth.mask() == 0
    }
}

/// A conjunct of a constraint: an OR of AND-arms.
#[derive(Debug, Clone)]
struct Clause {
    arms: Vec<Vec<Lit>>,
}

impl Clause {
    /// The same, its arms read whole: an arm whose comparisons of one
    /// subject can't all hold of a value holds only of NULL (each is "NULL
    /// or …"), so it says the subject is NULL — and is impossible besides
    /// a literal saying it isn't.
    fn normalized(self, spaces: &HashMap<String, Space>) -> Clause {
        let arms = self
            .arms
            .into_iter()
            .filter_map(|arm| {
                let mut preds: HashMap<&String, Vec<ValPred>> = HashMap::new();
                for l in &arm {
                    if let Lit::Val(c, p) = l {
                        preds.entry(c).or_default().push(p.clone());
                    }
                }
                let null: Vec<String> = preds
                    .iter()
                    .filter(|(c, ps)| spaces.get(**c).is_some_and(|s| s.contradictory(ps)))
                    .map(|(c, _)| (*c).clone())
                    .collect();
                if null.is_empty() {
                    return Some(arm);
                }
                if arm
                    .iter()
                    .any(|l| matches!(l, Lit::NotNull(c) if null.contains(c)))
                {
                    return None;
                }
                let mut out: Vec<Lit> = arm
                    .into_iter()
                    .filter(|l| !matches!(l, Lit::Val(c, _) if null.contains(c)))
                    .collect();
                out.extend(null.into_iter().map(Lit::IsNull));
                Some(out)
            })
            .collect();
        Clause { arms }
    }

    /// The names its literals are about.
    fn names(&self) -> impl Iterator<Item = &String> {
        self.arms
            .iter()
            .flatten()
            .flat_map(|l| -> Box<dyn Iterator<Item = &String>> {
                match l {
                    Lit::NotNull(c) | Lit::IsNull(c) | Lit::Val(c, _) => {
                        Box::new(std::iter::once(c))
                    }
                    Lit::SomeNonNull(cs) | Lit::AllNonNull(cs) => Box::new(cs.iter()),
                    Lit::Atom { .. } | Lit::Other => Box::new(std::iter::empty()),
                }
            })
    }
}

/// How the values of a column compare with constants: what makes two
/// constants the same value, or different ones.
#[derive(Debug, Clone, Default)]
pub(crate) struct Space {
    kind: SpaceKind,
    /// Different strings are different values: an enum, or text / varchar
    /// under a deterministic collation.
    distinct_strings: bool,
    /// Every value a non-NULL column can hold, when there are few: an
    /// enum's labels (`enum_in` takes nothing else), `true` and `false`.
    domain: Option<Vec<Literal>>,
    /// An integer type (not numeric): its values are integers only.
    integral: bool,
    /// Bounds every non-NULL value is known to lie within (a refinement's
    /// range or bounds, see [`Space::with_refinement`]): `(value,
    /// inclusive)`.
    known_lo: Option<(Value, bool)>,
    known_hi: Option<(Value, bool)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum SpaceKind {
    /// Constants say nothing about each other.
    #[default]
    Opaque,
    /// The integer types, compared by integer constants (`int4in` reads
    /// them all as the same number, and a `numeric` constant equal to an
    /// integer is that integer).
    Int,
    Bool,
    /// Strings compared as written: the same text is the same value.
    Str,
    /// `numeric`, `date`, `timestamp` or `timestamptz`, compared in the
    /// type's total order (see [`crate::refine_bounds`]: numeric's NaN
    /// above every number and its infinities, a date's infinities at the
    /// ends) by the constants its input function reads exactly.
    Ord(crate::refine_bounds::OrdKind),
}

/// A constant's value, in its space (a space's ordered values are all of
/// one variant, so the derived order is theirs).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Value {
    Int(i128),
    Bool(bool),
    Str(String),
    Ord(crate::refine_bounds::OrdPoint),
}

/// `preds` with the ORs of conditions ([`ValPred::AnyOf`]) last: each of
/// their arms is read within what the others leave.
fn or_last(preds: &[ValPred]) -> impl Iterator<Item = &ValPred> {
    let or = |p: &&ValPred| matches!(p, ValPred::AnyOf(_));
    preds
        .iter()
        .filter(move |p| !or(p))
        .chain(preds.iter().filter(or))
}

/// An interval of an ordered space: its lower and upper bounds, each
/// `(value, inclusive)` (`None`: unbounded).
#[derive(Debug, Clone)]
struct Interval(Option<(Value, bool)>, Option<(Value, bool)>);

impl Interval {
    /// Bounded below by `b` too.
    fn raise(&mut self, b: (Value, bool)) {
        self.0 = Some(match self.0.take() {
            Some(l) if l.0 > b.0 || (l.0 == b.0 && !l.1) => l,
            _ => b,
        });
    }

    /// Bounded above by `b` too.
    fn lower(&mut self, b: (Value, bool)) {
        self.1 = Some(match self.1.take() {
            Some(h) if h.0 < b.0 || (h.0 == b.0 && !h.1) => h,
            _ => b,
        });
    }

    /// The smallest interval holding both.
    fn hull(self, other: Interval) -> Interval {
        let lo = match (self.0, other.0) {
            (Some(a), Some(b)) => Some(if a.0 < b.0 || (a.0 == b.0 && a.1) {
                a
            } else {
                b
            }),
            _ => None,
        };
        let hi = match (self.1, other.1) {
            (Some(a), Some(b)) => Some(if a.0 > b.0 || (a.0 == b.0 && a.1) {
                a
            } else {
                b
            }),
            _ => None,
        };
        Interval(lo, hi)
    }
}

impl Space {
    /// The space of a column of type `t` under `collation`.
    pub(crate) fn of(
        t: PgTypeOid,
        collation: Option<crate::oid::PgCollationOid>,
        snapshot: &PgCatalog,
    ) -> Space {
        use crate::pg_catalog::oid;
        let base = snapshot.unwrap_domain(t);
        let deterministic = crate::refine::deterministic(collation, snapshot);
        if [oid::INT2, oid::INT4, oid::INT8].contains(&base) {
            return Space {
                kind: SpaceKind::Int,
                integral: true,
                ..Space::default()
            };
        }
        if let Some(kind) = crate::refine_bounds::OrdKind::of(base, snapshot) {
            return Space {
                kind: SpaceKind::Ord(kind),
                ..Space::default()
            };
        }
        if base == oid::BOOL {
            return Space {
                kind: SpaceKind::Bool,
                domain: Some(vec![Literal::boolean(true), Literal::boolean(false)]),
                ..Space::default()
            };
        }
        if [oid::TEXT, oid::VARCHAR, oid::BPCHAR, oid::NAME].contains(&base) {
            return Space {
                kind: SpaceKind::Str,
                distinct_strings: deterministic && (base == oid::TEXT || base == oid::VARCHAR),
                ..Space::default()
            };
        }
        if snapshot
            .pg_type
            .get(&base)
            .is_some_and(|ty| ty.typtype == crate::pg_catalog::TypType::Enum)
        {
            let labels = snapshot
                .pg_enum
                .get(&base)
                .map(|ls| {
                    ls.iter()
                        .map(|l| Literal {
                            text: l.enumlabel.clone(),
                            kind: LitKind::String,
                        })
                        .collect()
                })
                .unwrap_or_default();
            return Space {
                kind: SpaceKind::Str,
                distinct_strings: true,
                domain: Some(labels),
                ..Space::default()
            };
        }
        Space::default()
    }

    /// The space with every value one of `values` (printed as
    /// [`crate::refine::Refinement::values`] are): what a value refined so
    /// can hold.
    pub(crate) fn with_values(mut self, values: Option<&BTreeSet<String>>) -> Space {
        let Some(values) = values else {
            return self;
        };
        let kind = match self.kind {
            SpaceKind::Int => LitKind::Integer,
            SpaceKind::Bool => LitKind::Boolean,
            SpaceKind::Str => LitKind::String,
            SpaceKind::Opaque | SpaceKind::Ord(_) => return self,
        };
        let refined: Vec<Literal> = values
            .iter()
            .map(|v| Literal {
                text: v.clone(),
                kind,
            })
            .collect();
        self.domain = Some(match self.domain.take() {
            None => refined,
            Some(d) => d
                .into_iter()
                .filter(|x| refined.iter().any(|v| self.same(x, v)))
                .collect(),
        });
        self
    }

    /// The space with every value within what `r` (a value's refinement)
    /// says: one of its values, or of the few integers of its range, and
    /// within its range or bounds.
    pub(crate) fn with_refinement(self, r: &crate::refine::Refinement) -> Space {
        let mut s = self.with_values(r.enumerated().as_ref());
        match s.kind {
            SpaceKind::Int => {
                if let Some(range) = r.int_bounds() {
                    s.known_lo = range.lo.map(|v| (Value::Int(v), true));
                    s.known_hi = range.hi.map(|v| (Value::Int(v), true));
                }
            }
            SpaceKind::Ord(kind) => {
                if let Some(b) = r.bounds.filter(|b| b.kind == kind) {
                    s.known_lo = b.lo.map(|b| (Value::Ord(b.point), b.inclusive));
                    s.known_hi = b.hi.map(|b| (Value::Ord(b.point), b.inclusive));
                }
            }
            _ => {}
        }
        s
    }

    /// `l` as printed in a [`crate::refine::Refinement::values`] set.
    pub(crate) fn print(&self, l: &Literal) -> Option<String> {
        Some(match self.value(l)? {
            Value::Int(i) => i.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Str(s) => s,
            Value::Ord(_) => return None,
        })
    }

    /// The values a non-NULL value satisfying every one of `preds` can
    /// hold, when finitely many (see [`Space::candidates`]).
    pub(crate) fn candidates_of(&self, preds: &[ValPred]) -> Option<Vec<Literal>> {
        self.candidates(preds)
    }

    fn value(&self, l: &Literal) -> Option<Value> {
        use crate::refine_bounds::{Num, OrdKind, OrdPoint};
        match (self.kind, l.kind) {
            (SpaceKind::Int, LitKind::Integer) => l.text.parse().ok().map(Value::Int),
            (SpaceKind::Int, LitKind::String) => {
                crate::literal_input::parse_pg_integer(&l.text).map(Value::Int)
            }
            // `i = 2.0` compares as numeric: `i` is 2. (`i < 2.5` says
            // nothing here.)
            (SpaceKind::Int, LitKind::Numeric) => Num::parse(&l.text)?.to_integer().map(Value::Int),
            (SpaceKind::Ord(OrdKind::Numeric), LitKind::Integer | LitKind::Numeric) => {
                Num::parse(&l.text).map(|n| Value::Ord(OrdPoint::Finite(n)))
            }
            (SpaceKind::Ord(kind), LitKind::String) => kind.read(&l.text).map(Value::Ord),
            (SpaceKind::Ord(kind), LitKind::Point(_)) => l.as_point(kind).map(Value::Ord),
            (SpaceKind::Bool, LitKind::Boolean) => Some(Value::Bool(l.text == "true")),
            (SpaceKind::Str, LitKind::String) => Some(Value::Str(l.text.clone())),
            _ => None,
        }
    }

    /// `a` and `b` are surely the same value.
    fn same(&self, a: &Literal, b: &Literal) -> bool {
        matches!((self.value(a), self.value(b)), (Some(x), Some(y)) if x == y)
    }

    /// `a` and `b` are surely different values.
    fn distinct(&self, a: &Literal, b: &Literal) -> bool {
        match (self.value(a), self.value(b)) {
            (Some(Value::Str(x)), Some(Value::Str(y))) => self.distinct_strings && x != y,
            (Some(x), Some(y)) => x != y,
            _ => false,
        }
    }

    fn int(&self, l: &Literal) -> Option<i128> {
        match self.value(l)? {
            Value::Int(i) if self.kind == SpaceKind::Int => Some(i),
            _ => None,
        }
    }

    /// `l`'s value in the space's order (of an integer or ordered space).
    fn ordered(&self, l: &Literal) -> Option<Value> {
        match (self.kind, self.value(l)?) {
            (SpaceKind::Int, v @ Value::Int(_)) | (SpaceKind::Ord(_), v @ Value::Ord(_)) => Some(v),
            _ => None,
        }
    }

    /// Whether a non-NULL value `x` surely lies outside the known bounds.
    fn outside_known(&self, x: &Literal) -> bool {
        let Some(x) = self.ordered(x) else {
            return false;
        };
        self.known_lo
            .as_ref()
            .is_some_and(|(lo, inc)| x < *lo || (x == *lo && !inc))
            || self
                .known_hi
                .as_ref()
                .is_some_and(|(hi, inc)| x > *hi || (x == *hi && !inc))
    }

    /// Whether a non-NULL value `x` surely fails `p`.
    fn fails(&self, p: &ValPred, x: &Literal) -> bool {
        match p {
            ValPred::In(vs) => vs.iter().all(|v| self.distinct(x, v)),
            ValPred::NotIn(vs) => vs.iter().any(|v| self.same(x, v)),
            ValPred::Cmp(op, v) => match (self.ordered(x), self.ordered(v)) {
                (Some(x), Some(v)) => !match op {
                    CmpOp::Lt => x < v,
                    CmpOp::Le => x <= v,
                    CmpOp::Gt => x > v,
                    CmpOp::Ge => x >= v,
                },
                _ => false,
            },
            // Every arm has a predicate `x` fails.
            ValPred::AnyOf(arms) => arms.iter().all(|arm| arm.iter().any(|q| self.fails(q, x))),
        }
    }

    /// The values a non-NULL column satisfying every one of `preds` can
    /// hold, when they are finitely many (and known).
    fn candidates(&self, preds: &[ValPred]) -> Option<Vec<Literal>> {
        let mut cands = self.domain.clone();
        // An integer between two near bounds is one of the few between.
        if cands.is_none()
            && let Some(crate::refine::IntRange {
                lo: Some(lo),
                hi: Some(hi),
            }) = self.bounds(preds)
            && hi >= lo
            && hi - lo < crate::refine::ENUMERATED
        {
            cands = Some(
                (lo..=hi)
                    .map(|v| Literal {
                        text: v.to_string(),
                        kind: LitKind::Integer,
                    })
                    .collect(),
            );
        }
        for p in preds {
            // One of the arms' values, when each arm has few.
            let any_of;
            let vs = match p {
                ValPred::In(vs) => vs,
                ValPred::AnyOf(arms) => {
                    let per_arm: Option<Vec<Vec<Literal>>> =
                        arms.iter().map(|arm| self.candidates(arm)).collect();
                    let Some(per_arm) = per_arm else { continue };
                    let mut all: Vec<Literal> = Vec::new();
                    for v in per_arm.into_iter().flatten() {
                        if !all.contains(&v) {
                            all.push(v);
                        }
                    }
                    any_of = all;
                    &any_of
                }
                _ => continue,
            };
            cands = Some(match cands {
                None => vs.clone(),
                Some(cs) => cs
                    .into_iter()
                    .filter(|x| vs.iter().any(|v| !self.distinct(x, v)))
                    .collect(),
            });
        }
        cands.map(|cs| {
            cs.into_iter()
                .filter(|x| !self.outside_known(x) && !preds.iter().any(|p| self.fails(p, x)))
                .collect()
        })
    }

    /// The bounds the ordering comparisons and value lists among `preds`
    /// leave a non-NULL integer column (`None` for a space of another kind).
    pub(crate) fn bounds(&self, preds: &[ValPred]) -> Option<crate::refine::IntRange> {
        if self.kind != SpaceKind::Int || !self.integral {
            return None;
        }
        let mut r = crate::refine::IntRange::default();
        for p in or_last(preds) {
            let b = match p {
                ValPred::Cmp(op, v) => {
                    let Some(v) = self.int(v) else { continue };
                    match op {
                        CmpOp::Gt => crate::refine::IntRange::at_least(v + 1),
                        CmpOp::Ge => crate::refine::IntRange::at_least(v),
                        CmpOp::Lt => crate::refine::IntRange {
                            lo: None,
                            hi: Some(v - 1),
                        },
                        CmpOp::Le => crate::refine::IntRange {
                            lo: None,
                            hi: Some(v),
                        },
                    }
                }
                ValPred::In(vs) => {
                    let ints: Option<Vec<i128>> = vs.iter().map(|v| self.int(v)).collect();
                    let Some(ints) = ints else { continue };
                    crate::refine::IntRange {
                        lo: ints.iter().min().copied(),
                        hi: ints.iter().max().copied(),
                    }
                }
                ValPred::NotIn(_) => continue,
                // The hull of what each arm leaves of the bounds so far.
                ValPred::AnyOf(arms) => {
                    let empty = |r: &crate::refine::IntRange| matches!(r, crate::refine::IntRange { lo: Some(l), hi: Some(h) } if l > h);
                    let mut live = arms
                        .iter()
                        .filter_map(|arm| self.bounds(arm))
                        .map(|b| b.meet(&r))
                        .filter(|r| !empty(r));
                    let Some(first) = live.next() else {
                        // No arm can hold: no row is there to bound.
                        continue;
                    };
                    live.fold(first, |a, b| a.hull(&b))
                }
            };
            r = r.meet(&b);
        }
        Some(r)
    }

    /// The bounds the ordering comparisons and value lists among `preds`
    /// leave a non-NULL `numeric`, `date`, `timestamp` or `timestamptz`
    /// column, in the type's order (`None` for a space of another kind).
    pub(crate) fn ord_bounds(&self, preds: &[ValPred]) -> Option<crate::refine_bounds::OrdRange> {
        use crate::refine_bounds::{OrdBound, OrdRange};
        let SpaceKind::Ord(kind) = self.kind else {
            return None;
        };
        let point = |l: &Literal| match self.ordered(l) {
            Some(Value::Ord(p)) => Some(p),
            _ => None,
        };
        let mut r = OrdRange::unbounded(kind);
        for p in or_last(preds) {
            let b = match p {
                ValPred::Cmp(op, v) => {
                    let Some(v) = point(v) else { continue };
                    let bound = Some(OrdBound {
                        point: v,
                        inclusive: matches!(op, CmpOp::Ge | CmpOp::Le),
                    });
                    match op {
                        CmpOp::Gt | CmpOp::Ge => OrdRange {
                            kind,
                            lo: bound,
                            hi: None,
                        },
                        CmpOp::Lt | CmpOp::Le => OrdRange {
                            kind,
                            lo: None,
                            hi: bound,
                        },
                    }
                }
                ValPred::In(vs) => {
                    let points: Option<Vec<_>> = vs.iter().map(point).collect();
                    let Some(mut ranges) =
                        points.map(|ps| ps.into_iter().map(|p| OrdRange::exactly(kind, p)))
                    else {
                        continue;
                    };
                    let Some(first) = ranges.next() else { continue };
                    let Some(hull) = ranges.try_fold(first, |a, b| a.hull(&b)) else {
                        continue;
                    };
                    hull
                }
                ValPred::NotIn(_) => continue,
                // The hull of what each arm leaves of the bounds so far.
                ValPred::AnyOf(arms) => {
                    let mut live = arms
                        .iter()
                        .filter_map(|arm| self.ord_bounds(arm))
                        .map(|b| b.meet(&r))
                        .filter(|r| !r.is_empty());
                    let Some(first) = live.next() else {
                        // No arm can hold: no row is there to bound.
                        continue;
                    };
                    let Some(hull) = live.try_fold(first, |a, b| a.hull(&b)) else {
                        continue;
                    };
                    hull
                }
            };
            r = r.meet(&b);
        }
        Some(r)
    }

    /// The interval the ordering comparisons among `preds` (and `extra`)
    /// leave a non-NULL column, within its known bounds: whether it is
    /// surely empty.
    fn interval_empty<'p>(&self, preds: impl IntoIterator<Item = &'p ValPred>) -> bool {
        if !matches!(self.kind, SpaceKind::Int | SpaceKind::Ord(_)) {
            return false;
        }
        self.interval(preds).is_none()
    }

    /// The interval the ordering comparisons among `preds` leave a
    /// non-NULL column of an ordered space, within its known bounds, as
    /// its `(lower, upper)` bounds; `None` when it is surely empty. An OR
    /// of conditions ([`ValPred::AnyOf`]) leaves the hull of what each of
    /// its arms leaves of that interval.
    fn interval<'p>(&self, preds: impl IntoIterator<Item = &'p ValPred>) -> Option<Interval> {
        let mut acc = Interval(self.known_lo.clone(), self.known_hi.clone());
        let mut ors: Vec<&Vec<Vec<ValPred>>> = Vec::new();
        for p in preds {
            match p {
                ValPred::Cmp(op, v) => {
                    let Some(v) = self.ordered(v) else { continue };
                    match op {
                        CmpOp::Gt | CmpOp::Ge => acc.raise((v, *op == CmpOp::Ge)),
                        CmpOp::Lt | CmpOp::Le => acc.lower((v, *op == CmpOp::Le)),
                    }
                }
                ValPred::AnyOf(arms) => ors.push(arms),
                ValPred::In(_) | ValPred::NotIn(_) => {}
            }
        }
        let mut acc = self.normalized(acc)?;
        for arms in ors {
            let mut hull: Option<Interval> = None;
            for arm in arms {
                let Some(mut i) = self.interval(arm) else {
                    continue;
                };
                if let Some(l) = acc.0.clone() {
                    i.raise(l);
                }
                if let Some(h) = acc.1.clone() {
                    i.lower(h);
                }
                let Some(i) = self.normalized(i) else {
                    continue;
                };
                hull = Some(match hull {
                    None => i,
                    Some(h) => h.hull(i),
                });
            }
            // No arm can hold.
            acc = hull?;
        }
        Some(acc)
    }

    /// `i` with an integer space's open bounds closed (no value lies
    /// strictly between two consecutive integers); `None` when empty.
    fn normalized(&self, Interval(mut lo, mut hi): Interval) -> Option<Interval> {
        if self.integral {
            let step = |b: Option<(Value, bool)>, d: i128| match b {
                Some((Value::Int(v), false)) => v.checked_add(d).map(|v| (Value::Int(v), true)),
                b => b,
            };
            lo = step(lo, 1);
            hi = step(hi, -1);
        }
        match (&lo, &hi) {
            (Some(l), Some(h)) if l.0 > h.0 || (l.0 == h.0 && !(l.1 && h.1)) => None,
            _ => Some(Interval(lo, hi)),
        }
    }

    /// Whether `preds` (what holds of a non-NULL column) can't all hold.
    pub(crate) fn contradictory(&self, preds: &[ValPred]) -> bool {
        self.candidates(preds).is_some_and(|c| c.is_empty()) || self.interval_empty(preds)
    }

    /// Whether `p` surely fails for a non-NULL column satisfying `preds`.
    fn refutes(&self, preds: &[ValPred], p: &ValPred) -> bool {
        if let Some(cands) = self.candidates(preds) {
            return cands.iter().all(|x| self.fails(p, x));
        }
        match p {
            // Each value is excluded by what is known.
            ValPred::In(vs) => vs
                .iter()
                .all(|v| self.outside_known(v) || preds.iter().any(|q| self.fails(q, v))),

            ValPred::NotIn(_) => false,
            ValPred::Cmp(..) => self.interval_empty(preds.iter().chain([p])),
            // Every arm is refuted.
            ValPred::AnyOf(arms) => arms.iter().all(|arm| {
                let mut all = preds.to_vec();
                all.extend(arm.iter().cloned());
                self.contradictory(&all)
            }),
        }
    }
}

/// The CHECK constraints of one relation (and the ones PG implies).
#[derive(Debug, Clone, Default)]
pub(crate) struct RelationChecks {
    clauses: Vec<Clause>,
    /// The clauses about expression subjects (see [`Subject`]): read only
    /// for the facts about expressions they prove, after the columns'.
    expr_clauses: Vec<Clause>,
    /// How each column's values compare with constants.
    spaces: HashMap<String, Space>,
    /// The expression subjects literals name (see [`Subject`]).
    subjects: HashMap<String, Subject>,
    /// The subject a `jsonb_typeof(x)` subject is of, by name: non-NULL
    /// as `x` is.
    typeof_of: HashMap<String, String>,
    /// What [`Self::derive`] returned before (see [`DeriveMemo`]).
    derived: DeriveMemo,
}

/// What [`RelationChecks::derive`] returned for a FROM entry, with every
/// answer of the [`Knowledge`] it read on the way. `derive` is a function
/// of the constraints, the alias and those answers alone, so a call whose
/// knowledge gives the same answers to the same questions returns the
/// same facts. A query recomputes what its constraints prove each time it
/// learns something (a WHERE, each WHEN, each join), mostly about other
/// columns: the solver need not run again then. Shared by the clones of
/// one relation's checks (the catalog keeps them, so every query of the
/// catalog reads them).
#[derive(Clone, Default)]
struct DeriveMemo(DeriveMemoMap);

/// The results [`DeriveMemo`] keeps: per alias, with the questions each
/// answered.
type DeriveMemoMap =
    std::sync::Arc<std::sync::Mutex<HashMap<String, Vec<(KnowledgeTrace, super::Facts)>>>>;

impl std::fmt::Debug for DeriveMemo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeriveMemo")
    }
}

/// The most results [`DeriveMemo`] keeps per alias: past it, the oldest
/// is forgotten (a lookup compares the knowledge of each one kept).
const MAX_DERIVED: usize = 64;

/// Every question a [`Knowledge`] was asked, by column, with its answer.
#[derive(Default)]
struct KnowledgeTrace {
    non_null: Vec<(String, bool)>,
    null: Vec<(String, bool)>,
    equals: Vec<(String, Option<Literal>)>,
    preds: Vec<(String, Vec<ValPred>)>,
}

impl KnowledgeTrace {
    /// Whether `k` answers every question as recorded.
    fn holds(&self, k: &Knowledge<'_>) -> bool {
        self.non_null.iter().all(|(c, v)| (k.non_null)(c) == *v)
            && self.null.iter().all(|(c, v)| (k.null)(c) == *v)
            && self.equals.iter().all(|(c, v)| (k.equals)(c) == *v)
            && self.preds.iter().all(|(c, v)| (k.preds)(c) == *v)
    }
}

/// `f`, answering each question once and recording it in `trace`.
fn recorded<T: Clone>(
    f: &dyn Fn(&str) -> T,
    trace: &std::cell::RefCell<Vec<(String, T)>>,
) -> impl Fn(&str) -> T {
    move |c: &str| {
        if let Some((_, v)) = trace.borrow().iter().find(|(d, _)| d == c) {
            return v.clone();
        }
        let v = f(c);
        trace.borrow_mut().push((c.to_owned(), v.clone()));
        v
    }
}

/// What a query knows of one row of the relation (keyed by column name).
pub(crate) struct Knowledge<'a> {
    pub non_null: &'a dyn Fn(&str) -> bool,
    pub null: &'a dyn Fn(&str) -> bool,
    pub equals: &'a dyn Fn(&str) -> Option<Literal>,
    /// What holds of the column's value if it is non-NULL.
    pub preds: &'a dyn Fn(&str) -> Vec<ValPred>,
}

/// What reading a constraint needs to know of the relation's columns, and
/// what its operators and functions resolved to when it was created.
#[derive(Clone, Copy)]
struct Cx<'a> {
    is_composite: &'a dyn Fn(&str) -> bool,
    column_type: &'a dyn Fn(&str) -> Option<PgTypeOid>,
    snapshot: &'a PgCatalog,
    trust: &'a TrustedNodes,
    /// The expression subjects read so far, by name (see [`Subject`]).
    subjects: &'a std::cell::RefCell<HashMap<String, Subject>>,
    /// Reading the body of a `LANGUAGE sql` function a constraint calls:
    /// what its parameters (by name and as `$n`) stand for.
    env: Option<&'a HashMap<String, Subject>>,
    /// How many function bodies deep the reading is.
    depth: usize,
    /// The readings are exact about NULL: [`dnf`]'s positive reading is
    /// TRUE (not merely not FALSE) and its negative one FALSE (not merely
    /// not TRUE) — or, as ever, weaker ones allowing more rows. What
    /// needs the plain readings (a WHEN not taken is not TRUE) drops it
    /// ([`Cx::plain`]).
    exact: bool,
}

impl Cx<'_> {
    /// The same, reading not FALSE / not TRUE.
    fn plain(&self) -> Self {
        Cx {
            exact: false,
            ..*self
        }
    }
}

/// How many function bodies deep a constraint is read.
const MAX_INLINE_DEPTH: usize = 8;

/// What a literal of a constraint is about: a column, or an expression
/// over one whose value a JSON constraint speaks of — a key of a jsonb
/// value (`x -> 'k'`, as text `x ->> 'k'`) or the JSON type of one
/// (`jsonb_typeof(x)`), with the built-in operators and function — or a
/// call tree over the relation's columns (see [`ExprSubject`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Subject {
    Column(String),
    Field(Box<Subject>, String, bool),
    Typeof(Box<Subject>),
    Expr(ExprSubject),
}

// `ast::Node` carries no `Eq` / `Hash` (a few of its nodes hold floats);
// a subject is equal to itself and the name identifies it.
impl Eq for Subject {}

impl std::hash::Hash for Subject {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name().hash(state);
    }
}

/// An expression over the relation's columns a constraint compares with
/// constants: a tree of plain function calls, constants and columns (see
/// [`super::exprs::function_tree`]) whose every call resolved, when the
/// constraint was created, to an IMMUTABLE routine. The value is typed
/// `numeric` for the reading of its constants (see [`Subject::ty`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExprSubject {
    /// The expression as the constraint wrote it, its columns bare.
    node: ast::Node,
    /// The routine each call resolved to, in tree order (the same order
    /// as [`super::exprs::FunctionTree::calls`]).
    procs: Vec<crate::oid::PgProcOid>,
    /// Every call is strict (a NULL argument gives a NULL result), so an
    /// arm of a clause saying a column it reads is NULL has it NULL.
    strict: bool,
    /// The columns it reads.
    columns: HashSet<String>,
}

impl ExprSubject {
    fn node(&self, qualifier: Option<&str>) -> ast::Node {
        let mut node = self.node.clone();
        node.rewrite(&mut |_| true, &mut |n| {
            let ast::Node::ColumnRef(c) = n else {
                return;
            };
            let Some(name) = crate::expr::extract_string_fields(&c.fields)
                .last()
                .cloned()
            else {
                return;
            };
            let mut fields: Vec<Option<ast::Node>> = Vec::new();
            if let Some(q) = qualifier {
                fields.push(string_node(q));
            }
            fields.push(string_node(&name));
            c.fields = fields;
            c.location = -1;
        });
        node
    }

    fn renamed(&self, rename: &dyn Fn(&str) -> String) -> ExprSubject {
        let mut node = self.node.clone();
        node.rewrite(&mut |_| true, &mut |n| {
            let ast::Node::ColumnRef(c) = n else {
                return;
            };
            let Some(name) = crate::expr::extract_string_fields(&c.fields)
                .last()
                .cloned()
            else {
                return;
            };
            c.fields = vec![string_node(&rename(&name))];
            c.location = -1;
        });
        ExprSubject {
            node,
            procs: self.procs.clone(),
            strict: self.strict,
            columns: self.columns.iter().map(|c| rename(c)).collect(),
        }
    }
}

impl Subject {
    /// The name literals know it by: a column's own, or one no column has.
    pub(crate) fn name(&self) -> String {
        match self {
            Subject::Column(c) => c.clone(),
            // By the expression without its source locations and the
            // routines it resolved to: the same call tree written twice
            // in a constraint is one subject.
            Subject::Expr(e) => format!(
                "\u{2}Expr({}, {:?})",
                super::exprs::key(Some(&e.node)),
                e.procs
            ),
            other => format!("\u{2}{other:?}"),
        }
    }

    /// The type of its values.
    fn ty(&self, column_type: &dyn Fn(&str) -> Option<PgTypeOid>) -> Option<PgTypeOid> {
        use crate::pg_catalog::oid;
        match self {
            Subject::Column(c) => column_type(c),
            Subject::Field(_, _, false) => Some(oid::JSONB),
            Subject::Field(_, _, true) | Subject::Typeof(_) => Some(oid::TEXT),
            // The ordered space of `numeric` reads every integer and
            // numeric constant exactly, and never strengthens one as an
            // integer's.
            Subject::Expr(_) => Some(oid::NUMERIC),
        }
    }

    /// Whether it is, or is a key / JSON type of, a call tree (see
    /// [`ExprSubject`]).
    fn over_call_tree(&self) -> bool {
        match self {
            Subject::Expr(_) => true,
            Subject::Field(x, _, _) | Subject::Typeof(x) => x.over_call_tree(),
            Subject::Column(_) => false,
        }
    }

    /// The routines the expression's calls resolved to, in tree order (none
    /// for the other subjects).
    fn procs(&self) -> &[crate::oid::PgProcOid] {
        match self {
            Subject::Expr(e) => &e.procs,
            _ => &[],
        }
    }

    /// The same, over the column `rename` gives.
    fn renamed(&self, rename: &dyn Fn(&str) -> String) -> Subject {
        match self {
            Subject::Column(c) => Subject::Column(rename(c)),
            Subject::Field(x, k, t) => Subject::Field(Box::new(x.renamed(rename)), k.clone(), *t),
            Subject::Typeof(x) => Subject::Typeof(Box::new(x.renamed(rename))),
            Subject::Expr(e) => Subject::Expr(e.renamed(rename)),
        }
    }

    /// The expression as the parser makes it, its column qualified by
    /// `qualifier` (or bare): what a query reading it writes.
    pub(crate) fn node(&self, qualifier: Option<&str>) -> ast::Node {
        match self {
            Subject::Column(c) => ast::Node::ColumnRef(NodeBox::new(ast::ColumnRef {
                fields: qualifier
                    .into_iter()
                    .chain([c.as_str()])
                    .map(string_node)
                    .collect(),
                location: -1,
            })),
            Subject::Field(x, k, text) => ast::Node::AExpr(NodeBox::new(ast::AExpr {
                kind: ast::AExprKind::AexprOp,
                name: vec![string_node(if *text { "->>" } else { "->" })],
                lexpr: Some(x.node(qualifier)),
                rexpr: Some(ast::Node::AConst(NodeBox::new(ast::AConst {
                    isnull: false,
                    val: Some(ast::AConstValue::String(ast::String { sval: k.clone() })),
                    location: -1,
                }))),
                rexpr_list_start: -1,
                rexpr_list_end: -1,
                location: -1,
            })),
            Subject::Typeof(x) => ast::Node::FuncCall(NodeBox::new(ast::FuncCall {
                funcname: vec![string_node("jsonb_typeof")],
                args: vec![Some(x.node(qualifier))],
                funcformat: ast::CoercionForm::CoerceExplicitCall,
                location: -1,
                ..Default::default()
            })),
            Subject::Expr(e) => e.node(qualifier),
        }
    }
}

fn string_node(s: &str) -> Option<ast::Node> {
    Some(ast::Node::String(NodeBox::new(ast::String {
        sval: s.to_owned(),
    })))
}

impl Cx<'_> {
    /// What `n` is about, when a literal can be: a column, a parameter
    /// standing for one, or a key / JSON type of one — or a call tree over
    /// the relation's columns (see [`ExprSubject`]).
    fn subject_of(&self, n: Option<&ast::Node>) -> Option<Subject> {
        use crate::nonnull::{JsonbBuiltin as J, StrictNode as S};
        let n = n?;
        let subject = match n {
            ast::Node::ColumnRef(_) => {
                let c = column_name(Some(n))?;
                match self.env {
                    // A body's names are its parameters.
                    Some(env) => env.get(&c).cloned(),
                    None => ((self.column_type)(&c).is_some() && !(self.is_composite)(&c))
                        .then_some(Subject::Column(c)),
                }
            }
            ast::Node::ParamRef(p) => self.env?.get(&format!("${}", p.number)).cloned(),
            // A conversion of a jsonb value (of a domain over jsonb) to
            // jsonb changes nothing.
            ast::Node::TypeCast(tc) => {
                let inner = self.subject_of(tc.arg.as_ref())?;
                let target =
                    crate::ddl::util::resolve_type_name(tc.type_name.as_ref()?, self.snapshot)?;
                let jsonb = crate::pg_catalog::oid::JSONB;
                (target == jsonb
                    && inner
                        .ty(self.column_type)
                        .is_some_and(|t| self.snapshot.unwrap_domain(t) == jsonb))
                .then_some(inner)
            }
            ast::Node::AExpr(e) => {
                let op = crate::expr::extract_string_fields(&e.name).join(".");
                let text = match op.as_str() {
                    "->" if self.trust.trusts(e.location, S::Jsonb(J::Field)) => false,
                    "->>" if self.trust.trusts(e.location, S::Jsonb(J::FieldText)) => true,
                    _ => return None,
                };
                // Over a column (or a key of one) only: a call tree's
                // facts are its value's, matched with the routines it
                // resolved to (see [`ExprSubject`]).
                let x = self
                    .subject_of(e.lexpr.as_ref())
                    .filter(|x| !x.over_call_tree())?;
                let key = string_constant(e.rexpr.as_ref())?;
                Some(Subject::Field(Box::new(x), key, text))
            }
            ast::Node::FuncCall(f) if self.trust.trusts(f.location, S::Jsonb(J::Typeof)) => {
                let [arg] = f.args.as_slice() else {
                    return self.expr_subject(n);
                };
                self.subject_of(arg.as_ref())
                    .filter(|x| !x.over_call_tree())
                    .map(|x| Subject::Typeof(Box::new(x)))
            }
            _ => None,
        };
        subject.or_else(|| self.expr_subject(n))
    }

    /// The expression subject `n` is, when it is a call tree over the
    /// relation's columns whose every call resolved to an IMMUTABLE routine
    /// — and, inside a `LANGUAGE sql` body, never (its names are the
    /// body's parameters).
    fn expr_subject(&self, n: &ast::Node) -> Option<Subject> {
        if self.env.is_some() {
            return None;
        }
        let tree = super::exprs::function_tree(Some(n))?;
        for c in &tree.columns {
            if (self.column_type)(c).is_none() || (self.is_composite)(c) {
                return None;
            }
        }
        let mut procs = Vec::with_capacity(tree.calls.len());
        let mut strict = true;
        for f in &tree.calls {
            let proc = self.trust.call(f.location)?;
            let p = self.snapshot.pg_proc.get(&proc)?;
            // The constraint held when the row was written; the query runs
            // later, under other settings. A query that may set a STABLE
            // routine's GUCs sees another value, so only IMMUTABLE counts.
            if p.provolatile != crate::pg_catalog::ProVolatile::Immutable {
                return None;
            }
            // A parameter left to its DEFAULT runs that expression too,
            // and nothing says it is immutable.
            if f.args.len() != p.proargtypes.len() {
                return None;
            }
            // The routine's current strictness, and the argument
            // coercions' as the constraint resolved them: a NULL column
            // argument gives a NULL result only then.
            strict &= p.proisstrict
                && self
                    .trust
                    .trusts(f.location, crate::nonnull::StrictNode::Func);
            procs.push(proc);
        }
        let subject = Subject::Expr(ExprSubject {
            node: n.clone(),
            procs,
            strict,
            columns: tree.columns.into_iter().collect(),
        });
        // A name some column has would mix the two up in the literals'
        // maps.
        if (self.column_type)(&subject.name()).is_some() {
            return None;
        }
        Some(subject)
    }

    /// Whether the subject named `name` is an expression (see
    /// [`ExprSubject`]).
    fn expr_name(&self, name: &str) -> bool {
        matches!(self.subjects.borrow().get(name), Some(Subject::Expr(_)))
    }

    /// The name of what `n` is about (see [`Cx::subject_of`]), registered.
    fn subject(&self, n: Option<&ast::Node>) -> Option<String> {
        let s = self.subject_of(n)?;
        let name = s.name();
        if !matches!(s, Subject::Column(_)) {
            self.subjects.borrow_mut().insert(name.clone(), s);
        }
        Some(name)
    }

    /// The type of the values of the subject named `name`.
    fn subject_type(&self, name: &str) -> Option<PgTypeOid> {
        match self.subjects.borrow().get(name) {
            Some(s) => s.ty(self.column_type),
            None => (self.column_type)(name),
        }
    }

    /// Whether every column `n` reads is one the reading can speak of: a
    /// column of the relation — and, reading a CHECK against another
    /// catalog (see [`RelationChecks::check_implied_by`]), one both
    /// describe the same way.
    fn reads_known_columns(&self, n: &ast::Node) -> bool {
        ast::Node::nodes(n).all(|(node, _)| match node {
            typedpg_pg_query::NodeRef::ColumnRef(c) => {
                crate::expr::extract_string_fields(&c.fields)
                    .last()
                    .is_some_and(|name| (self.column_type)(name).is_some())
            }
            _ => true,
        })
    }
}

/// `f`, asked once per argument.
fn memoized<'a>(f: &'a dyn Fn(&str) -> bool) -> impl Fn(&str) -> bool + 'a {
    let cache = std::cell::RefCell::new(HashMap::<String, bool>::new());
    move |c: &str| {
        if let Some(&v) = cache.borrow().get(c) {
            return v;
        }
        let v = f(c);
        cache.borrow_mut().insert(c.to_owned(), v);
        v
    }
}

/// For each `jsonb_typeof(x)` subject of `subjects`, by name, `x`'s name.
fn typeof_of(subjects: &HashMap<String, Subject>) -> HashMap<String, String> {
    subjects
        .iter()
        .filter_map(|(n, s)| match s {
            Subject::Typeof(x) => Some((n.clone(), x.name())),
            _ => None,
        })
        .collect()
}

/// A string constant (`'k'`).
fn string_constant(n: Option<&ast::Node>) -> Option<String> {
    match n? {
        ast::Node::AConst(c) if !c.isnull => match c.val.as_ref()? {
            ast::AConstValue::String(s) => Some(s.sval.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// The arms past which an OR of DNF arms grows too large to keep.
const MAX_ARMS: usize = 16;

/// The most values a column is split into cases over.
const MAX_CASES: usize = 8;

/// What the constraints prove of a row, as column names.
#[derive(Debug, Clone, Default)]
struct Solved {
    /// No row can be what the query knows of it.
    contradiction: bool,
    non_null: HashSet<String>,
    null: HashSet<String>,
    preds: HashMap<String, Vec<ValPred>>,
    /// Sets of columns at least one of which is non-NULL.
    disjunctions: Vec<BTreeSet<String>>,
    /// What is known of each opaque atom's truth value ([`Lit::Atom`]), by
    /// its key.
    atoms: HashMap<String, TruthSet>,
}

impl RelationChecks {
    /// The enforced CHECK constraints of relation `relid`, the bounds of
    /// the partitions it is (and has), and its `MATCH FULL` foreign keys.
    /// A `NO INHERIT` CHECK doesn't bind the rows of children a scan of
    /// the relation also returns, so it is skipped when the relation has
    /// any; nor does a foreign key.
    pub(crate) fn of(snapshot: &PgCatalog, relid: PgClassOid) -> Option<RelationChecks> {
        // Read once per catalog state: a relation's constraints, the
        // functions they call, are the same for every query. Not while a
        // DDL statement runs: it changes the catalog as it goes (a view's
        // nullability is worked out again after a constraint is dropped).
        if crate::expr::inline::resolving() {
            return Self::build(snapshot, relid);
        }
        let cache = snapshot.relation_checks.clone();
        if let Some(hit) = cache.lock().ok().and_then(|c| c.get(&relid).cloned()) {
            return hit;
        }
        let built = Self::build(snapshot, relid);
        if let Ok(mut c) = cache.lock() {
            c.insert(relid, built.clone());
        }
        built
    }

    fn build(snapshot: &PgCatalog, relid: PgClassOid) -> Option<RelationChecks> {
        let has_children = snapshot.pg_inherits.iter().any(|i| i.inhparent == relid);
        let partitioned = snapshot
            .pg_class
            .get(&relid)
            .is_some_and(|c| c.relkind == crate::pg_catalog::RelKind::Partitioned);
        let attrs = snapshot.attributes_of(relid);
        let is_composite = |name: &str| {
            attrs
                .iter()
                .find(|a| a.attname == name)
                .is_none_or(|a| crate::coerce::is_complex(a.atttypid, snapshot))
        };
        let column_type = |name: &str| attrs.iter().find(|a| a.attname == name).map(|a| a.atttypid);
        let untrusted = TrustedNodes::default();
        let subjects = std::cell::RefCell::new(HashMap::new());
        let mut clauses = Vec::new();
        let mut constraints: Vec<_> = snapshot
            .pg_constraint
            .values()
            .filter(|c| {
                c.conrelid == relid
                    && c.contype == crate::pg_catalog::ConType::Check
                    && c.conenforced
            })
            .collect();
        constraints.sort_by_key(|c| c.oid);
        for con in constraints {
            let Some(def) = snapshot.check_defs.get(&con.oid) else {
                continue;
            };
            if def.no_inherit && has_children {
                continue;
            }
            let crate::ddl::tables::check_inherit::StoredExpr::Written(expr) = &def.expr else {
                continue;
            };
            let cx = Cx {
                is_composite: &is_composite,
                column_type: &column_type,
                snapshot,
                trust: def.trusted.as_ref().unwrap_or(&untrusted),
                subjects: &subjects,
                env: None,
                depth: 0,
                exact: false,
            };
            for conjunct in conjuncts((**expr).as_ref()) {
                for arms in cnf(conjunct, &cx) {
                    if arms
                        .iter()
                        .any(|arm| arm.iter().any(|l| !matches!(l, Lit::Other)))
                    {
                        clauses.push(Clause { arms });
                    }
                }
            }
        }
        clauses.extend(partition_clauses(snapshot, relid));
        if !has_children || partitioned {
            clauses.extend(match_full_clauses(snapshot, relid));
        }
        if clauses.is_empty() {
            return None;
        }
        Some(Self::assemble(
            snapshot,
            attrs,
            &column_type,
            clauses,
            subjects.into_inner(),
        ))
    }

    /// The checks `clauses` (over the columns `attrs` and the expression
    /// `subjects` they name) make up, the ones about expression subjects
    /// kept apart for the facts about expressions they prove.
    fn assemble(
        snapshot: &PgCatalog,
        attrs: &[crate::pg_catalog::PgAttribute],
        column_type: &dyn Fn(&str) -> Option<PgTypeOid>,
        clauses: Vec<Clause>,
        subjects: HashMap<String, Subject>,
    ) -> RelationChecks {
        Self::assembled(snapshot, attrs, column_type, clauses, subjects, true)
    }

    /// [`Self::assemble`], keeping every clause — `split_expressions`
    /// false — among the ones [`Self::solve`] reads (an implication has no
    /// use for the facts about expressions, only for whether any row can
    /// satisfy the clauses).
    fn assembled(
        snapshot: &PgCatalog,
        attrs: &[crate::pg_catalog::PgAttribute],
        column_type: &dyn Fn(&str) -> Option<PgTypeOid>,
        clauses: Vec<Clause>,
        subjects: HashMap<String, Subject>,
        split_expressions: bool,
    ) -> RelationChecks {
        let mut spaces: HashMap<String, Space> = attrs
            .iter()
            .map(|a| {
                (
                    a.attname.clone(),
                    Space::of(a.atttypid, a.attcollation, snapshot),
                )
            })
            .collect();
        for (name, s) in &subjects {
            if let Some(t) = s.ty(column_type) {
                spaces.insert(name.clone(), Space::of(t, None, snapshot));
            }
        }
        let typeof_of = typeof_of(&subjects);
        let clauses: Vec<Clause> = clauses.into_iter().map(|c| c.normalized(&spaces)).collect();
        let (expr_clauses, clauses): (Vec<Clause>, Vec<Clause>) = if split_expressions {
            clauses
                .into_iter()
                .partition(|c| c.names().any(|n| subjects.contains_key(n)))
        } else {
            (Vec::new(), clauses)
        };
        RelationChecks {
            clauses,
            expr_clauses,
            spaces,
            subjects,
            typeof_of,
            derived: DeriveMemo::default(),
        }
    }

    /// Whether `expr` — a CHECK constraint's expression, or a view's WHERE,
    /// over the row of relation `relid`, its operators and functions as
    /// `trust` says they resolved — is surely FALSE (not NULL) for the row
    /// `k` describes: the constraints it alone makes up can't hold of it.
    /// What can't be read refutes nothing.
    pub(crate) fn surely_false(
        snapshot: &PgCatalog,
        relid: PgClassOid,
        expr: Option<&ast::Node>,
        trust: &TrustedNodes,
        k: &Knowledge<'_>,
    ) -> bool {
        Self::refuted_expr(
            snapshot,
            snapshot.attributes_of(relid),
            expr,
            trust,
            k,
            false,
        )
    }

    /// Whether `expr`, as [`Self::surely_false`] reads it, is surely not
    /// TRUE — FALSE or NULL — for the row `k` describes: what fails a
    /// view's WITH CHECK OPTION (ExecWithCheckOptions runs ExecQual, which
    /// takes NULL for FALSE).
    pub(crate) fn surely_not_true(
        snapshot: &PgCatalog,
        relid: PgClassOid,
        expr: Option<&ast::Node>,
        trust: &TrustedNodes,
        k: &Knowledge<'_>,
    ) -> bool {
        Self::refuted_expr(
            snapshot,
            snapshot.attributes_of(relid),
            expr,
            trust,
            k,
            true,
        )
    }

    /// Whether a domain's CHECK `expr` — over `VALUE`, of type
    /// `value_type` under `collation`, its operators and functions as
    /// `trust` says they resolved — is surely FALSE for the non-NULL
    /// constant `v`: coercing `v` to the domain fails
    /// (ExecEvalConstraintCheck; a NULL result passes).
    pub(crate) fn domain_check_surely_false(
        snapshot: &PgCatalog,
        value_type: PgTypeOid,
        collation: Option<crate::oid::PgCollationOid>,
        expr: Option<&ast::Node>,
        trust: &TrustedNodes,
        v: &Literal,
    ) -> bool {
        // domainAddCheckConstraint reads `VALUE` as a column of this name.
        let value = crate::pg_catalog::PgAttribute {
            attrelid: crate::pg_catalog::PG_CLASS_RELID,
            attname: "value".to_owned(),
            atttypid: value_type,
            attnum: 1,
            attnotnull: false,
            atthasdef: false,
            attgenerated: None,
            atttypmod: None,
            attidentity: None,
            attcollation: collation,
            attislocal: true,
            attinhcount: 0,
        };
        let is_value = |c: &str| c == "value";
        let not_null = |_: &str| false;
        let equals = |c: &str| is_value(c).then(|| v.clone());
        let no_preds = |_: &str| Vec::new();
        let k = Knowledge {
            non_null: &is_value,
            null: &not_null,
            equals: &equals,
            preds: &no_preds,
        };
        Self::refuted_expr(
            snapshot,
            std::slice::from_ref(&value),
            expr,
            trust,
            &k,
            false,
        )
    }

    /// Whether `expr`, over the columns `attrs`, is surely FALSE for the
    /// row `k` describes — or, `exact`, surely not TRUE (see [`Cx::exact`]).
    fn refuted_expr(
        snapshot: &PgCatalog,
        attrs: &[crate::pg_catalog::PgAttribute],
        expr: Option<&ast::Node>,
        trust: &TrustedNodes,
        k: &Knowledge<'_>,
        exact: bool,
    ) -> bool {
        let is_composite = |name: &str| {
            attrs
                .iter()
                .find(|a| a.attname == name)
                .is_none_or(|a| crate::coerce::is_complex(a.atttypid, snapshot))
        };
        let column_type = |name: &str| attrs.iter().find(|a| a.attname == name).map(|a| a.atttypid);
        let subjects = std::cell::RefCell::new(HashMap::new());
        let cx = Cx {
            is_composite: &is_composite,
            column_type: &column_type,
            snapshot,
            trust,
            subjects: &subjects,
            env: None,
            depth: 0,
            exact,
        };
        let mut clauses = Vec::new();
        for conjunct in conjuncts(expr) {
            for arms in cnf(conjunct, &cx) {
                // No arm: FALSE (exact: not TRUE) whatever the row.
                if arms.is_empty()
                    || arms
                        .iter()
                        .any(|arm| arm.iter().any(|l| !matches!(l, Lit::Other)))
                {
                    clauses.push(Clause { arms });
                }
            }
        }
        if clauses.is_empty() {
            return false;
        }
        let checks = Self::assemble(
            snapshot,
            attrs,
            &column_type,
            clauses,
            subjects.into_inner(),
        );
        // A row no value can be (an enum column given no label of it) is
        // rejected before any constraint is evaluated.
        let nothing = RelationChecks {
            clauses: Vec::new(),
            derived: DeriveMemo::default(),
            ..checks.clone()
        };
        !nothing.contradicts(k) && checks.contradicts(k)
    }

    /// Whether `new_expr` — a conjunct of an enforced CHECK constraint of
    /// relation `new_relid` of `new_snapshot`, its operators and functions
    /// resolved as `new_trust` says — is weakly implied by the enforced
    /// CHECK constraints of relation `old_relid` of `old_snapshot`: every
    /// row for which none of them is FALSE is a row for which it isn't
    /// either. A new constraint on a column may then reject no row the
    /// deployed schema let through.
    ///
    /// Columns are compared by name: one whose type or collation differs
    /// between the catalogs, or that only one of them has, is not reasoned
    /// about — nor are expression subjects reading it — so nothing is
    /// concluded from what may mean something else now. An expression
    /// subject's name carries the routines its calls resolved to, so a
    /// routine re-created between the catalogs doesn't match.
    pub(crate) fn check_implied_by(
        old_snapshot: &PgCatalog,
        old_relid: PgClassOid,
        new_snapshot: &PgCatalog,
        new_relid: PgClassOid,
        new_expr: Option<&ast::Node>,
        new_trust: &TrustedNodes,
    ) -> bool {
        let old_attrs = old_snapshot.attributes_of(old_relid);
        let new_attrs = new_snapshot.attributes_of(new_relid);
        // A column both catalogs describe the same way.
        let shared = |name: &str| -> bool {
            let described = |attrs: &[crate::pg_catalog::PgAttribute]| {
                attrs
                    .iter()
                    .find(|a| a.attname == name)
                    .map(|a| (a.atttypid, a.attcollation))
            };
            match (described(old_attrs), described(new_attrs)) {
                (Some(o), Some(n)) => o == n,
                _ => false,
            }
        };
        // What reading an expression over each catalog's relation may say.
        let old_is_composite = |name: &str| {
            !shared(name)
                || old_attrs
                    .iter()
                    .find(|a| a.attname == name)
                    .is_none_or(|a| crate::coerce::is_complex(a.atttypid, old_snapshot))
        };
        let old_column_type = |name: &str| {
            old_attrs
                .iter()
                .find(|a| a.attname == name && shared(name))
                .map(|a| a.atttypid)
        };
        let new_is_composite = |name: &str| {
            !shared(name)
                || new_attrs
                    .iter()
                    .find(|a| a.attname == name)
                    .is_none_or(|a| crate::coerce::is_complex(a.atttypid, new_snapshot))
        };
        let new_column_type = |name: &str| {
            new_attrs
                .iter()
                .find(|a| a.attname == name && shared(name))
                .map(|a| a.atttypid)
        };
        let subjects = std::cell::RefCell::new(HashMap::new());
        let untrusted = TrustedNodes::default();
        let mut clauses = Vec::new();
        let has_children = old_snapshot
            .pg_inherits
            .iter()
            .any(|i| i.inhparent == old_relid);
        let mut constraints: Vec<_> = old_snapshot
            .pg_constraint
            .values()
            .filter(|c| {
                c.conrelid == old_relid
                    && c.contype == crate::pg_catalog::ConType::Check
                    && c.conenforced
            })
            .collect();
        constraints.sort_by_key(|c| c.oid);
        for con in constraints {
            let Some(def) = old_snapshot.check_defs.get(&con.oid) else {
                continue;
            };
            if def.no_inherit && has_children {
                continue;
            }
            let crate::ddl::tables::check_inherit::StoredExpr::Written(expr) = &def.expr else {
                continue;
            };
            let cx = Cx {
                is_composite: &old_is_composite,
                column_type: &old_column_type,
                snapshot: old_snapshot,
                trust: def.trusted.as_ref().unwrap_or(&untrusted),
                subjects: &subjects,
                env: None,
                depth: 0,
                exact: false,
            };
            for conjunct in conjuncts((**expr).as_ref()) {
                for arms in cnf(conjunct, &cx) {
                    if arms
                        .iter()
                        .any(|arm| arm.iter().any(|l| !matches!(l, Lit::Other)))
                    {
                        clauses.push(Clause { arms });
                    }
                }
            }
        }
        // The arms in which the new conjunct is FALSE: no row may be in
        // any of them — its being FALSE is the one way the old checks fail
        // to imply it.
        let cx = Cx {
            is_composite: &new_is_composite,
            column_type: &new_column_type,
            snapshot: new_snapshot,
            trust: new_trust,
            subjects: &subjects,
            env: None,
            depth: 0,
            exact: true,
        };
        let Some(arms) = dnf(new_expr, false, &cx) else {
            return false;
        };
        let nothing = |_: &str| false;
        let no_value = |_: &str| None;
        let no_preds = |_: &str| Vec::new();
        let k = Knowledge {
            non_null: &nothing,
            null: &nothing,
            equals: &no_value,
            preds: &no_preds,
        };
        let subjects = subjects.into_inner();
        arms.into_iter().all(|arm| {
            let mut all = clauses.clone();
            all.push(Clause { arms: vec![arm] });
            Self::assembled(
                new_snapshot,
                new_attrs,
                &new_column_type,
                all,
                subjects.clone(),
                false,
            )
            .contradicts(&k)
        })
    }

    /// The constraints over the columns of a relation exposing column `c`
    /// as `rename(c)` (a view's plain columns): one it doesn't expose gets
    /// a name no column has, so nothing is known of it.
    pub(crate) fn renamed(&self, rename: impl Fn(&str) -> Option<String>) -> RelationChecks {
        let column = |c: &str| rename(c).unwrap_or_else(|| format!("\u{1}hidden:{c}"));
        // An expression subject is renamed over its renamed column.
        let renamed_subjects: HashMap<String, Subject> = self
            .subjects
            .iter()
            .map(|(n, s)| (n.clone(), s.renamed(&column)))
            .collect();
        let name = |c: &String| match renamed_subjects.get(c) {
            Some(s) => s.name(),
            None => column(c),
        };
        let lit = |l: &Lit| match l {
            Lit::NotNull(c) => Lit::NotNull(name(c)),
            Lit::IsNull(c) => Lit::IsNull(name(c)),
            Lit::Val(c, p) => Lit::Val(name(c), p.clone()),
            Lit::SomeNonNull(cs) => Lit::SomeNonNull(cs.iter().map(name).collect()),
            Lit::AllNonNull(cs) => Lit::AllNonNull(cs.iter().map(name).collect()),
            // Its key is the expression's text: a view's column names are
            // not in it.
            Lit::Atom { key, truth } => Lit::Atom {
                key: key.clone(),
                truth: *truth,
            },
            Lit::Other => Lit::Other,
        };
        let clause = |cl: &Clause| Clause {
            arms: cl
                .arms
                .iter()
                .map(|arm| arm.iter().map(lit).collect())
                .collect(),
        };
        RelationChecks {
            clauses: self.clauses.iter().map(clause).collect(),
            expr_clauses: self.expr_clauses.iter().map(clause).collect(),
            spaces: self
                .spaces
                .iter()
                .map(|(c, s)| (name(c), s.clone()))
                .collect(),
            typeof_of: typeof_of(
                &renamed_subjects
                    .values()
                    .map(|s| (s.name(), s.clone()))
                    .collect(),
            ),
            subjects: renamed_subjects
                .into_values()
                .map(|s| (s.name(), s))
                .collect(),
            derived: DeriveMemo::default(),
        }
    }

    fn space(&self, c: &str) -> Space {
        self.spaces.get(c).cloned().unwrap_or_default()
    }

    /// How column `c`'s values compare, without a copy.
    fn space_ref(&self, c: &str) -> &Space {
        static OPAQUE: std::sync::LazyLock<Space> = std::sync::LazyLock::new(Space::default);
        self.spaces.get(c).unwrap_or(&OPAQUE)
    }

    /// Run the constraints over what `k` (and `assume`: a column holding a
    /// value) says of a row, until nothing new is learned.
    fn solve(&self, k: &Knowledge<'_>, assume: Option<(&str, &Literal)>) -> Solved {
        // What the query knows of a column is asked of every literal on
        // every pass: once per column is enough.
        let (non_null, null) = (memoized(k.non_null), memoized(k.null));
        let k = &Knowledge {
            non_null: &non_null,
            null: &null,
            equals: k.equals,
            preds: k.preds,
        };
        let mut s = Solved::default();
        if let Some((c, v)) = assume {
            s.preds
                .entry(c.to_owned())
                .or_default()
                .push(ValPred::In(vec![v.clone()]));
        }
        for _ in 0..=self.clauses.len() {
            let mut changed = false;
            for clause in &self.clauses {
                let survivors: Vec<&Vec<Lit>> = clause
                    .arms
                    .iter()
                    .filter(|arm| !self.arm_refuted(arm, k, &s))
                    .collect();
                match survivors.as_slice() {
                    // No row of the relation can be here.
                    [] => {
                        s.contradiction = true;
                        return s;
                    }
                    [arm] => {
                        for l in arm.iter() {
                            changed |= learn(&mut s, l);
                        }
                    }
                    _ => {}
                }
            }
            if !changed {
                break;
            }
        }
        // Two readings of one atom that no boolean value satisfies (`E`
        // and `NOT E`, read exactly).
        if s.atoms.values().any(|known| known.is_empty()) {
            s.contradiction = true;
            return s;
        }
        // What is known of a column can't hold.
        let mut cols: HashSet<String> = s.preds.keys().cloned().collect();
        cols.extend(s.non_null.iter().cloned());
        for c in &cols {
            let non_null = (k.non_null)(c) || s.non_null.contains(c);
            if non_null && ((k.null)(c) || s.null.contains(c)) {
                s.contradiction = true;
                return s;
            }
            if non_null && self.space(c).contradictory(&self.preds_of(c, k, &s)) {
                s.contradiction = true;
                return s;
            }
        }
        // One of the arms left holds: one of their witnesses is non-NULL
        // (every arm needs one).
        for clause in &self.clauses {
            let survivors: Vec<&Vec<Lit>> = clause
                .arms
                .iter()
                .filter(|arm| !self.arm_refuted(arm, k, &s))
                .collect();
            match survivors.as_slice() {
                [arm] => {
                    for l in arm.iter() {
                        if let Lit::SomeNonNull(cs) = l {
                            let left: BTreeSet<String> = cs
                                .iter()
                                .filter(|c| !(k.null)(c) && !s.null.contains(*c))
                                .cloned()
                                .collect();
                            if !left.is_empty() {
                                s.disjunctions.push(left);
                            }
                        }
                    }
                }
                arms if arms.len() > 1 => {
                    let mut either: BTreeSet<String> = BTreeSet::new();
                    for arm in arms {
                        let mut witness: BTreeSet<String> = arm
                            .iter()
                            .flat_map(|l| match l {
                                Lit::NotNull(c) => vec![c.clone()],
                                Lit::AllNonNull(cs) => cs.iter().cloned().collect(),
                                _ => Vec::new(),
                            })
                            .collect();
                        if witness.is_empty()
                            && let Some(cs) = arm
                                .iter()
                                .filter_map(|l| match l {
                                    Lit::SomeNonNull(cs) => Some(cs),
                                    _ => None,
                                })
                                .min_by_key(|cs| cs.len())
                        {
                            witness = cs.clone();
                        }
                        if witness.is_empty() {
                            either.clear();
                            break;
                        }
                        either.extend(witness);
                    }
                    either.retain(|c| !(k.null)(c) && !s.null.contains(c));
                    if !either.is_empty() {
                        s.disjunctions.push(either);
                    }
                }
                _ => {}
            }
        }
        s
    }

    /// What the constraints say of column `c`'s value, non-NULL, in a row
    /// the query knows `k` about (`None` when no row can be one).
    pub(crate) fn column_preds(&self, c: &str, k: &Knowledge<'_>) -> Option<Vec<ValPred>> {
        let s = self.solve(k, None);
        if s.contradiction {
            return None;
        }
        let mut preds = self.preds_of(c, k, &s);
        // A clause whose every arm left says `c` is one of some values
        // (`CHECK (n = 1 OR n = 2)`): one of the arms holds, so `c` is one
        // of them all.
        for clause in &self.clauses {
            let per_arm: Option<Vec<&Vec<Literal>>> = clause
                .arms
                .iter()
                .filter(|arm| !self.arm_refuted(arm, k, &s))
                .map(|arm| {
                    arm.iter().find_map(|l| match l {
                        Lit::Val(col, ValPred::In(vs)) if col == c => Some(vs),
                        _ => None,
                    })
                })
                .collect();
            if let Some(sets) = per_arm
                && !sets.is_empty()
            {
                preds.push(ValPred::In(sets.into_iter().flatten().cloned().collect()));
            }
        }
        Some(preds)
    }

    /// What the clauses about expressions add to `s` (what the columns'
    /// proved), until nothing new is learned.
    fn learn_expressions(&self, k: &Knowledge<'_>, s: &Solved) -> Solved {
        let (non_null, null) = (memoized(k.non_null), memoized(k.null));
        let k = &Knowledge {
            non_null: &non_null,
            null: &null,
            equals: k.equals,
            preds: k.preds,
        };
        let mut s = s.clone();
        for _ in 0..=self.expr_clauses.len() {
            let mut changed = false;
            for clause in &self.expr_clauses {
                let survivors: Vec<&Vec<Lit>> = clause
                    .arms
                    .iter()
                    .filter(|arm| !self.arm_refuted(arm, k, &s))
                    .collect();
                if let [arm] = survivors.as_slice() {
                    for l in arm.iter() {
                        changed |= learn(&mut s, l);
                    }
                    continue;
                }
                // Every arm left says a subject is one of some values (a
                // CASE over a JSON discriminant): it is one of them all.
                let Some(first) = survivors.first() else {
                    continue;
                };
                for c in first.iter().filter_map(|l| match l {
                    Lit::Val(c, ValPred::In(_)) => Some(c),
                    _ => None,
                }) {
                    let sets: Option<Vec<&Vec<Literal>>> = survivors
                        .iter()
                        .map(|arm| {
                            arm.iter().find_map(|l| match l {
                                Lit::Val(d, ValPred::In(vs)) if d == c => Some(vs),
                                _ => None,
                            })
                        })
                        .collect();
                    if let Some(sets) = sets {
                        let union = Lit::Val(
                            c.clone(),
                            ValPred::In(sets.into_iter().flatten().cloned().collect()),
                        );
                        changed |= learn(&mut s, &union);
                    }
                }
            }
            // An expression subject's value: a clause left with several
            // arms says it satisfies one arm's comparisons, provided every
            // arm left either states some or has it NULL — itself, or a
            // column a strict call reads (a NULL argument gives a NULL
            // result). An arm with neither may hold of any non-NULL value,
            // so it leaves the clause saying nothing.
            for clause in &self.expr_clauses {
                let survivors: Vec<&Vec<Lit>> = clause
                    .arms
                    .iter()
                    .filter(|arm| !self.arm_refuted(arm, k, &s))
                    .collect();
                if survivors.len() < 2 {
                    continue;
                }
                for (name, subject) in &self.subjects {
                    let Subject::Expr(e) = subject else {
                        continue;
                    };
                    let mut arms: Vec<Vec<ValPred>> = Vec::new();
                    let mut usable = true;
                    for arm in &survivors {
                        if arm.iter().any(|l| matches!(l, Lit::IsNull(a) if a == name)) {
                            continue;
                        }
                        if e.strict
                            && arm
                                .iter()
                                .any(|l| matches!(l, Lit::IsNull(a) if e.columns.contains(a)))
                        {
                            continue;
                        }
                        let preds: Vec<ValPred> = arm
                            .iter()
                            .filter_map(|l| match l {
                                Lit::Val(c, p) if c == name => Some(p.clone()),
                                _ => None,
                            })
                            .collect();
                        if preds.is_empty() {
                            usable = false;
                            break;
                        }
                        if !arms.contains(&preds) {
                            arms.push(preds);
                        }
                    }
                    if !usable || arms.is_empty() || arms.len() > MAX_ARMS {
                        continue;
                    }
                    if arms.len() == 1 {
                        for p in arms.into_iter().next().expect("one arm") {
                            changed |= learn(&mut s, &Lit::Val(name.clone(), p));
                        }
                    } else {
                        changed |= learn(&mut s, &Lit::Val(name.clone(), ValPred::AnyOf(arms)));
                    }
                }
            }
            if !changed {
                break;
            }
        }
        s
    }

    /// Whether `c` is known non-NULL: by the query or the constraints —
    /// or, the JSON type of a value, as that value is.
    fn non_null(&self, c: &str, k: &Knowledge<'_>, s: &Solved) -> bool {
        (k.non_null)(c)
            || s.non_null.contains(c)
            || self
                .typeof_of
                .get(c)
                .is_some_and(|x| self.non_null(x, k, s))
    }

    /// The facts about expressions the constraints prove of a row of FROM
    /// entry `alias` (see [`RelationChecks::derive`]): an expression
    /// subject proven non-NULL, and `x ->> 'k'` of a key `x -> 'k'` proven
    /// non-NULL whose JSON type isn't `null`. Each under the forms a
    /// query writes it in: qualified by the alias, or bare.
    fn expression_facts(&self, alias: &str, k: &Knowledge<'_>, s: &Solved) -> HashSet<String> {
        let keys = |subject: &Subject| {
            [Some(alias), None]
                .map(|q| super::exprs::key(Some(&subject.node(q))))
                .into_iter()
        };
        let mut out = HashSet::new();
        for (name, subject) in &self.subjects {
            // A call tree's non-NULL fact would be matched by its text
            // alone, whatever routines a query's calls resolve to: only its
            // value predicates, which carry them, leave the constraints.
            if !s.non_null.contains(name) || subject.over_call_tree() {
                continue;
            }
            out.extend(keys(subject));
            if let Subject::Field(x, key, false) = subject {
                // Its JSON type, or the JSON values it is one of
                // (`CASE (v -> 'type') WHEN '"a"'::jsonb …`), aren't null.
                let ty = Subject::Typeof(Box::new(subject.clone())).name();
                let not_json_null = self
                    .space(&ty)
                    .candidates(&self.preds_of(&ty, k, s))
                    .is_some_and(|ts| !ts.iter().any(|t| t.text == "null"))
                    || self
                        .space(name)
                        .candidates(&self.preds_of(name, k, s))
                        .is_some_and(|vs| !vs.iter().any(|v| v.text.trim() == "null"));
                if not_json_null {
                    out.extend(keys(&Subject::Field(x.clone(), key.clone(), true)));
                }
            }
        }
        out
    }

    /// Everything known of column `c`'s value when non-NULL.
    fn preds_of(&self, c: &str, k: &Knowledge<'_>, s: &Solved) -> Vec<ValPred> {
        let mut preds = (k.preds)(c);
        if let Some(v) = (k.equals)(c) {
            preds.push(ValPred::In(vec![v]));
        }
        if let Some(learned) = s.preds.get(c) {
            preds.extend(learned.iter().cloned());
        }
        preds
    }

    /// The columns worth splitting into cases: non-NULL ones known to hold
    /// one of a few values, that the constraints compare.
    fn splits(&self, k: &Knowledge<'_>, s: &Solved) -> Vec<(String, Vec<Literal>)> {
        let mut cols: Vec<&String> = self
            .clauses
            .iter()
            .flat_map(|cl| cl.arms.iter().flatten())
            .filter_map(|l| match l {
                Lit::Val(c, _) => Some(c),
                _ => None,
            })
            .collect();
        cols.sort();
        cols.dedup();
        cols.into_iter()
            .filter(|c| (k.non_null)(c) || s.non_null.contains(*c))
            .filter_map(|c| {
                let cands = self.space(c).candidates(&self.preds_of(c, k, s))?;
                (cands.len() > 1 && cands.len() <= MAX_CASES).then(|| (c.clone(), cands))
            })
            .collect()
    }

    /// What the constraints prove of a row the query knows `k` about:
    /// columns non-NULL or NULL, and sets of columns one of which is
    /// non-NULL — over the columns of FROM entry `alias`.
    pub(crate) fn derive(&self, alias: &str, k: &Knowledge<'_>) -> Facts {
        if let Ok(memo) = self.derived.0.lock()
            && let Some((_, facts)) = memo
                .get(alias)
                .and_then(|kept| kept.iter().rev().find(|(trace, _)| trace.holds(k)))
        {
            return facts.clone();
        }
        let trace = (
            std::cell::RefCell::new(Vec::new()),
            std::cell::RefCell::new(Vec::new()),
            std::cell::RefCell::new(Vec::new()),
            std::cell::RefCell::new(Vec::new()),
        );
        let facts = {
            let (non_null, null, equals, preds) = (
                recorded(k.non_null, &trace.0),
                recorded(k.null, &trace.1),
                recorded(k.equals, &trace.2),
                recorded(k.preds, &trace.3),
            );
            self.derive_uncached(
                alias,
                &Knowledge {
                    non_null: &non_null,
                    null: &null,
                    equals: &equals,
                    preds: &preds,
                },
            )
        };
        let trace = KnowledgeTrace {
            non_null: trace.0.into_inner(),
            null: trace.1.into_inner(),
            equals: trace.2.into_inner(),
            preds: trace.3.into_inner(),
        };
        if let Ok(mut memo) = self.derived.0.lock() {
            let kept = memo.entry(alias.to_owned()).or_default();
            if kept.len() == MAX_DERIVED {
                kept.remove(0);
            }
            kept.push((trace, facts.clone()));
        }
        facts
    }

    fn derive_uncached(&self, alias: &str, k: &Knowledge<'_>) -> Facts {
        let col = |c: &str| -> Col { (alias.to_owned(), c.to_owned()) };
        let s = self.solve(k, None);
        let mut out = Facts::default();
        if s.contradiction {
            return out;
        }
        let mut non_null = s.non_null.clone();
        // A column non-NULL whichever value the split column holds.
        for (c, cands) in self.splits(k, &s) {
            let mut common: Option<HashSet<String>> = None;
            for x in &cands {
                let case = self.solve(k, Some((&c, x)));
                if case.contradiction {
                    continue;
                }
                common = Some(match common {
                    None => case.non_null,
                    Some(prev) => prev.intersection(&case.non_null).cloned().collect(),
                });
            }
            non_null.extend(common.unwrap_or_default());
        }
        for c in &non_null {
            out = out.union(Facts::column(alias, c));
        }
        if !self.expr_clauses.is_empty() {
            let se = self.learn_expressions(k, &s);
            out.exprs.extend(self.expression_facts(alias, k, &se));
            // What the constraints say of each expression subject's value,
            // under the forms a query writes it in: qualified by the alias,
            // or bare. The routines it resolved to travel with each, so a
            // query's expression must resolve to the same ones.
            let mut seen: HashSet<(String, Vec<crate::oid::PgProcOid>, ValPred)> = HashSet::new();
            for (name, subject) in &self.subjects {
                if !matches!(subject, Subject::Expr(_)) {
                    continue;
                }
                let preds = self.preds_of(name, k, &se);
                if preds.is_empty() {
                    continue;
                }
                let procs = subject.procs().to_vec();
                for q in [Some(alias), None] {
                    let key = super::exprs::key(Some(&subject.node(q)));
                    for p in &preds {
                        let entry = (key.clone(), procs.clone(), p.clone());
                        if seen.insert(entry.clone()) {
                            out.expr_preds.push(entry);
                        }
                    }
                }
            }
        }
        for c in &s.null {
            out.nulls.insert(col(c));
        }
        for d in &s.disjunctions {
            out = out.union(Facts::disjunction(d.iter().map(|c| col(c)).collect()));
        }
        out
    }

    /// Whether no row of the relation can satisfy the constraints, with
    /// only its columns' own NOT NULL (`base_not_null`) known.
    pub(crate) fn contradict_alone(&self, base_not_null: &HashMap<String, bool>) -> bool {
        let non_null = |c: &str| base_not_null.get(c) == Some(&true);
        let nothing = |_: &str| false;
        let no_value = |_: &str| None;
        let no_preds = |_: &str| Vec::new();
        self.contradicts(&Knowledge {
            non_null: &non_null,
            null: &nothing,
            equals: &no_value,
            preds: &no_preds,
        })
    }

    /// Whether no row of the relation can be what `k` says of it.
    pub(crate) fn contradicts(&self, k: &Knowledge<'_>) -> bool {
        let s = self.solve(k, None);
        s.contradiction
            || self.splits(k, &s).iter().any(|(c, cands)| {
                cands
                    .iter()
                    .all(|x| self.solve(k, Some((c, x))).contradiction)
            })
    }

    /// Whether at least one of `cols` is non-NULL in every row `k`
    /// describes — case by case over a column holding one of a few values
    /// (`CHECK (kind IN ('a', 'b'))` with a CHECK per kind).
    pub(crate) fn some_non_null(&self, k: &Knowledge<'_>, cols: &[String]) -> bool {
        let proves = |s: &Solved| {
            s.contradiction
                || cols
                    .iter()
                    .any(|c| s.non_null.contains(c) || (k.non_null)(c))
                || s.disjunctions
                    .iter()
                    .any(|d| d.iter().all(|c| cols.contains(c)))
        };
        let s = self.solve(k, None);
        if s.contradiction {
            return false;
        }
        if proves(&s) {
            return true;
        }
        self.splits(k, &s)
            .iter()
            .any(|(c, cands)| cands.iter().all(|x| proves(&self.solve(k, Some((c, x))))))
    }

    /// Whether literal `l` is FALSE for the row `k` (and what was learned,
    /// `s`) describes.
    fn refuted(&self, l: &Lit, k: &Knowledge<'_>, s: &Solved) -> bool {
        let null = |c: &str| (k.null)(c) || s.null.contains(c);
        let non_null = |c: &str| self.non_null(c, k, s);
        match l {
            Lit::NotNull(c) => null(c),
            Lit::IsNull(c) => non_null(c),
            Lit::Val(c, p) => non_null(c) && self.space_ref(c).refutes(&self.preds_of(c, k, s), p),
            Lit::SomeNonNull(cs) => cs.iter().all(|c| null(c)),
            Lit::AllNonNull(cs) => cs.iter().any(|c| null(c)),
            Lit::Atom { key, truth } => s
                .atoms
                .get(key)
                .is_some_and(|known| known.contradicts(*truth)),
            Lit::Other => false,
        }
    }

    /// Whether the arm — an AND of literals — can't hold for a row `k` (and
    /// what was learned, `s`) describes: one of its literals is refuted
    /// once its own never-NULL literals are assumed. A literal saying a
    /// column is (or isn't) NULL, or an atom is exactly TRUE (or FALSE),
    /// never is NULL itself, so an arm requires what it says while the
    /// others are read: `[cl IS NOT NULL, cl < 1]` against `cl` in `[1,
    /// 72]` is no arm at all.
    fn arm_refuted(&self, arm: &[Lit], k: &Knowledge<'_>, s: &Solved) -> bool {
        let assumes = arm.iter().any(|l| match l {
            Lit::NotNull(_) | Lit::IsNull(_) | Lit::AllNonNull(_) => true,
            Lit::SomeNonNull(cs) => cs.len() == 1,
            Lit::Atom {
                truth: Truth::True | Truth::False,
                ..
            } => true,
            _ => false,
        });
        if !assumes {
            return arm.iter().any(|l| self.refuted(l, k, s));
        }
        let mut assumed = s.clone();
        for l in arm {
            match l {
                Lit::NotNull(_) | Lit::IsNull(_) | Lit::AllNonNull(_) => {
                    learn(&mut assumed, l);
                }
                // At least one of them is non-NULL: one of a single column
                // is that column's.
                Lit::SomeNonNull(cs) if cs.len() == 1 => {
                    learn(
                        &mut assumed,
                        &Lit::NotNull(cs.iter().next().expect("one").clone()),
                    );
                }
                Lit::Atom {
                    truth: Truth::True | Truth::False,
                    ..
                } => {
                    learn(&mut assumed, l);
                }
                _ => {}
            }
        }
        arm.iter().any(|l| self.refuted(l, k, &assumed))
    }
}

/// Add what the TRUE (or, for a [`Lit::Val`], not FALSE) literal `l`
/// says; whether it was new.
fn learn(s: &mut Solved, l: &Lit) -> bool {
    match l {
        Lit::NotNull(c) => s.non_null.insert(c.clone()),
        Lit::AllNonNull(cs) => {
            let mut changed = false;
            for c in cs {
                changed |= s.non_null.insert(c.clone());
            }
            changed
        }
        Lit::IsNull(c) => s.null.insert(c.clone()),
        Lit::Val(c, p) => {
            let preds = s.preds.entry(c.clone()).or_default();
            if preds.contains(p) {
                false
            } else {
                preds.push(p.clone());
                true
            }
        }
        // An atom required to hold: only what every reading of it agrees on
        // is known (`E` not FALSE and `E` not TRUE leave `E` NULL).
        Lit::Atom { key, truth } => {
            let known = s.atoms.entry(key.clone()).or_insert(TruthSet::ALL);
            let narrowed = known.intersect(TruthSet::of(*truth));
            let changed = narrowed != *known;
            *known = narrowed;
            changed
        }
        _ => false,
    }
}

/// The top-level conjuncts of the enforced CHECK constraints of relation
/// `relid` that bind every row a scan of it returns (a `NO INHERIT` one
/// doesn't when the relation has children, as in [`RelationChecks::of`]),
/// each with what its constraint resolved to when it was created.
fn binding_conjuncts(
    snapshot: &PgCatalog,
    relid: PgClassOid,
) -> Vec<(Option<&ast::Node>, &TrustedNodes)> {
    static UNTRUSTED: std::sync::LazyLock<TrustedNodes> =
        std::sync::LazyLock::new(TrustedNodes::default);
    let has_children = snapshot.pg_inherits.iter().any(|i| i.inhparent == relid);
    let mut out = Vec::new();
    for con in snapshot.pg_constraint.values().filter(|c| {
        c.conrelid == relid && c.contype == crate::pg_catalog::ConType::Check && c.conenforced
    }) {
        let Some(def) = snapshot.check_defs.get(&con.oid) else {
            continue;
        };
        if def.no_inherit && has_children {
            continue;
        }
        let crate::ddl::tables::check_inherit::StoredExpr::Written(expr) = &def.expr else {
            continue;
        };
        let trust = def.trusted.as_ref().unwrap_or(&UNTRUSTED);
        out.extend(conjuncts((**expr).as_ref()).into_iter().map(|c| (c, trust)));
    }
    out
}

/// The array columns of relation `relid` an enforced CHECK constraint keeps
/// NULL elements out of (see [`null_free_arrays`]).
pub(crate) fn null_free_array_columns(snapshot: &PgCatalog, relid: PgClassOid) -> HashSet<String> {
    binding_conjuncts(snapshot, relid)
        .into_iter()
        .filter_map(|(c, trust)| null_free_array(c, trust))
        .collect()
}

/// The columns of relation `relid` an enforced CHECK constraint keeps
/// finite (see [`finite_column`]).
pub(crate) fn finite_columns(snapshot: &PgCatalog, relid: PgClassOid) -> HashSet<String> {
    binding_conjuncts(snapshot, relid)
        .into_iter()
        .filter_map(|(c, trust)| finite_column(c, trust))
        .collect()
}

/// The column a constraint conjunct keeps finite: `isfinite(c)`, with the
/// built-in `isfinite`. Not FALSE, it is TRUE (`c` is finite) or NULL (`c`
/// is NULL).
pub(crate) fn finite_column(n: Option<&ast::Node>, trust: &impl Trust) -> Option<String> {
    let Some(ast::Node::FuncCall(f)) = n else {
        return None;
    };
    let [arg] = f.args.as_slice() else {
        return None;
    };
    trust
        .trusts(f.location, StrictNode::IsFinite)
        .then(|| column_name(arg.as_ref()))
        .flatten()
}

/// What a constraint expression allows its column `c`, of type `t` under
/// `collation`, when non-NULL: the values its conjuncts that are `c = v`,
/// `c IN (…)` or an OR of them leave of the type's, and the bounds its
/// comparisons with constants set (built-in ones, see [`dnf`]): an
/// integer's range, or a `numeric`'s, date's or timestamp's bounds. Values
/// only of a type that prints them as they compare
/// ([`crate::refine::Exact`]); `None` for a type with neither.
pub(crate) fn allowed_values(
    expr: Option<&ast::Node>,
    c: &str,
    t: PgTypeOid,
    collation: Option<crate::oid::PgCollationOid>,
    snapshot: &PgCatalog,
    trust: &TrustedNodes,
) -> Option<crate::refine::Refinement> {
    let exact = crate::refine::Exact::of(t, collation, snapshot).is_some();
    if !exact && crate::refine_bounds::OrdKind::of(t, snapshot).is_none() {
        return None;
    }
    let is_composite = |_: &str| false;
    let column_type = |n: &str| (n == c).then_some(t);
    let subjects = std::cell::RefCell::new(HashMap::new());
    let cx = Cx {
        is_composite: &is_composite,
        column_type: &column_type,
        snapshot,
        trust,
        subjects: &subjects,
        env: None,
        depth: 0,
        exact: false,
    };
    let space = Space::of(t, collation, snapshot);
    let mut preds = Vec::new();
    for conjunct in conjuncts(expr) {
        let Some(arms) = dnf(conjunct, true, &cx) else {
            continue;
        };
        // Every arm says `c` is one of some values: it is one of them all.
        let per_arm: Option<Vec<&Vec<Literal>>> = arms
            .iter()
            .map(|arm| {
                arm.iter().find_map(|l| match l {
                    Lit::Val(col, ValPred::In(vs)) if col == c => Some(vs),
                    _ => None,
                })
            })
            .collect();
        if let Some(sets) = per_arm {
            preds.push(ValPred::In(sets.into_iter().flatten().cloned().collect()));
        }
        // A single arm: everything it says of `c` holds (`VALUE > 0`).
        if let [arm] = arms.as_slice() {
            preds.extend(arm.iter().filter_map(|l| match l {
                Lit::Val(col, p @ ValPred::Cmp(..)) if col == c => Some(p.clone()),
                _ => None,
            }));
        }
    }
    // An expression saying nothing of `c` allows it anything: not the
    // candidates of its type's own space (an enum's labels, `true` and
    // `false`), which the type already says and the constraint must not be
    // credited with.
    if preds.is_empty() {
        return Some(crate::refine::Refinement::NONE);
    }
    let values = space
        .candidates(&preds)
        .filter(|_| exact)
        .and_then(|cands| cands.iter().map(|l| space.print(l)).collect());
    let range = space
        .bounds(&preds)
        .filter(|r| *r != crate::refine::IntRange::default());
    Some(
        crate::refine::Refinement {
            values: crate::refine::capped(values),
            range,
            ..crate::refine::Refinement::NONE
        }
        .with_bounds(space.ord_bounds(&preds)),
    )
}

/// The top-level AND conjuncts of a CHECK expression.
pub(crate) fn check_conjuncts(expr: Option<&ast::Node>) -> Vec<Option<&ast::Node>> {
    conjuncts(expr)
}

/// How conjunct `n` of a CHECK expression constrains column `c`, of type
/// `t` under `collation`: exactly `c IS NOT NULL`; exactly what a
/// refinement says — a conjunction of comparisons of `c` with constants
/// (`c > 0 AND c <= 10`), an OR of `c = v` / `c IN (…)` of a type whose
/// equal values print the same, `isfinite(c)` — or anything else. What
/// [`allowed_values`] reads of a conjunct it reads only in part (`c IN
/// ('a') OR length(c) > 3`, a comparison with another column) is `Other`:
/// the refinement then allows values the conjunct rejects.
pub(crate) fn read_conjunct(
    n: Option<&ast::Node>,
    c: &str,
    t: PgTypeOid,
    collation: Option<crate::oid::PgCollationOid>,
    snapshot: &PgCatalog,
    trust: &TrustedNodes,
) -> crate::condition::CheckReading {
    if finite_column(n, trust).is_some_and(|col| col == c) {
        return crate::condition::CheckReading::Allows(Box::new(crate::refine::Refinement {
            finite: true,
            ..crate::refine::Refinement::NONE
        }));
    }
    let is_composite = |_: &str| false;
    let column_type = |name: &str| (name == c).then_some(t);
    let subjects = std::cell::RefCell::new(HashMap::new());
    let cx = Cx {
        is_composite: &is_composite,
        column_type: &column_type,
        snapshot,
        trust,
        subjects: &subjects,
        env: None,
        depth: 0,
        exact: false,
    };
    let Some(arms) = dnf(n, true, &cx) else {
        return crate::condition::CheckReading::Other;
    };
    if let [arm] = arms.as_slice()
        && let [Lit::NotNull(col)] = arm.as_slice()
        && col == c
    {
        return crate::condition::CheckReading::NotNull;
    }
    let comparisons = !arms.is_empty()
        && arms
            .iter()
            .flatten()
            .all(|l| matches!(l, Lit::Val(col, ValPred::In(_) | ValPred::Cmp(..)) if col == c));
    // One conjunction of comparisons, or an OR of value lists.
    let shaped = arms.len() == 1
        || arms
            .iter()
            .all(|arm| matches!(arm.as_slice(), [Lit::Val(_, ValPred::In(_))]));
    if !comparisons || !shaped {
        return crate::condition::CheckReading::Other;
    }
    let lists = arms
        .iter()
        .flatten()
        .any(|l| matches!(l, Lit::Val(_, ValPred::In(_))));
    match allowed_values(n, c, t, collation, snapshot, trust) {
        // A value list kept only as bounds (of a type whose equal values
        // print differently) allows more than it.
        Some(r) if lists && r.values.is_none() => crate::condition::CheckReading::Other,
        Some(r) if r != crate::refine::Refinement::NONE => {
            crate::condition::CheckReading::Allows(Box::new(r))
        }
        _ => crate::condition::CheckReading::Other,
    }
}

/// The columns a constraint expression keeps finite (see [`finite_column`]).
pub(crate) fn finite_columns_of(expr: Option<&ast::Node>, trust: &impl Trust) -> Vec<String> {
    conjuncts(expr)
        .into_iter()
        .filter_map(|c| finite_column(c, trust))
        .collect()
}

/// The columns a constraint expression says hold no NULL element (see
/// [`null_free_array`]).
pub(crate) fn null_free_arrays(expr: Option<&ast::Node>, trust: &impl Trust) -> Vec<String> {
    conjuncts(expr)
        .into_iter()
        .filter_map(|c| null_free_array(c, trust))
        .collect()
}

/// The column a constraint conjunct says holds no NULL element:
/// `array_position(c, NULL) IS NULL`, with the built-in `array_position`.
/// The test is never NULL, so not FALSE is TRUE: the search found no NULL
/// — `c` is NULL, or a one-dimensional array (a multidimensional one fails
/// the search) none of whose elements is.
fn null_free_array(n: Option<&ast::Node>, trust: &impl Trust) -> Option<String> {
    let is_null_const = |n: Option<&ast::Node>| match n {
        Some(ast::Node::AConst(c)) => c.isnull,
        Some(ast::Node::TypeCast(tc)) => tc
            .arg
            .as_ref()
            .is_some_and(|a| matches!(a, ast::Node::AConst(c) if c.isnull)),
        _ => false,
    };
    let Some(ast::Node::NullTest(t)) = n else {
        return None;
    };
    if t.nulltesttype != ast::NullTestType::IsNull {
        return None;
    }
    let Some(ast::Node::FuncCall(f)) = t.arg.as_ref() else {
        return None;
    };
    let [array, needle] = f.args.as_slice() else {
        return None;
    };
    (trust.trusts(f.location, StrictNode::ArrayPosition) && is_null_const(needle.as_ref()))
        .then(|| column_name(array.as_ref()))
        .flatten()
}

/// The constraint partition `relid`'s bound and its ancestors' put on its
/// rows (`get_qual_from_partbound`), and — for a partitioned table — what
/// every one of its partitions' bounds does.
fn partition_clauses(snapshot: &PgCatalog, relid: PgClassOid) -> Vec<Clause> {
    use crate::ddl::tables::partbound::bound_facts;
    let mut out = Vec::new();
    let name = |rel: PgClassOid, attnum: i16| {
        snapshot
            .attributes_of(rel)
            .iter()
            .find(|a| a.attnum == attnum)
            .map(|a| a.attname.clone())
    };
    let mut part = relid;
    for _ in 0..64 {
        let Some(parent) = partition_parent(snapshot, part) else {
            break;
        };
        if let Some(f) = bound_facts(snapshot, parent, part) {
            for attnum in f.not_null {
                if let Some(c) = name(parent, attnum) {
                    out.push(Clause {
                        arms: vec![vec![Lit::NotNull(c)]],
                    });
                }
            }
            if let Some((attnum, values)) = f.values
                && let Some(c) = name(parent, attnum)
            {
                out.push(Clause {
                    arms: vec![vec![Lit::Val(c, ValPred::In(values))]],
                });
            }
        }
        part = parent;
    }
    for c in below_not_null(snapshot, relid, 0) {
        out.push(Clause {
            arms: vec![vec![Lit::NotNull(c)]],
        });
    }
    out
}

/// The partitioned table `part` is a partition of.
pub(crate) fn partition_parent(snapshot: &PgCatalog, part: PgClassOid) -> Option<PgClassOid> {
    if !snapshot.partition_bounds.contains_key(&part) {
        return None;
    }
    snapshot
        .pg_inherits
        .iter()
        .find(|i| i.inhrelid == part)
        .map(|i| i.inhparent)
}

/// The columns every partition of partitioned table `rel` (recursively)
/// keeps non-NULL by its bound: a row is in one of them. Nothing for one
/// without partitions.
fn below_not_null(snapshot: &PgCatalog, rel: PgClassOid, depth: u32) -> HashSet<String> {
    use crate::ddl::tables::partbound::bound_facts;
    if depth > 32 || !snapshot.partition_specs.contains_key(&rel) {
        return HashSet::new();
    }
    let attrs = snapshot.attributes_of(rel);
    let mut common: Option<HashSet<String>> = None;
    for child in crate::ddl::tables::inherit::children_of(snapshot, rel) {
        let mut here: HashSet<String> = bound_facts(snapshot, rel, child)
            .map(|f| {
                f.not_null
                    .iter()
                    .filter_map(|&n| attrs.iter().find(|a| a.attnum == n))
                    .map(|a| a.attname.clone())
                    .collect()
            })
            .unwrap_or_default();
        here.extend(below_not_null(snapshot, child, depth + 1));
        common = Some(match common {
            None => here,
            Some(prev) => prev.intersection(&here).cloned().collect(),
        });
    }
    common.unwrap_or_default()
}

/// A `MATCH FULL` foreign key of `relid` over several columns: its
/// columns are all NULL or none is (`RI_FKey_check` rejects a mix). Not
/// with the relation's RI triggers disabled.
fn match_full_clauses(snapshot: &PgCatalog, relid: PgClassOid) -> Vec<Clause> {
    if crate::ddl::tables::inherit::fk_triggers_disabled(snapshot, relid) {
        return Vec::new();
    }
    let attrs = snapshot.attributes_of(relid);
    let mut out = Vec::new();
    let mut fks: Vec<_> = snapshot
        .pg_constraint
        .values()
        .filter(|c| {
            c.conrelid == relid
                && c.contype == crate::pg_catalog::ConType::ForeignKey
                && c.conenforced
                && c.conkey.len() > 1
                && snapshot
                    .fk_details
                    .get(&c.oid)
                    .is_some_and(|d| d.match_full())
        })
        .collect();
    fks.sort_by_key(|c| c.oid);
    for fk in fks {
        let cols: Option<Vec<String>> = fk
            .conkey
            .iter()
            .map(|&n| {
                attrs
                    .iter()
                    .find(|a| a.attnum == n)
                    .map(|a| a.attname.clone())
            })
            .collect();
        let Some(cols) = cols else { continue };
        out.push(Clause {
            arms: vec![
                cols.iter().map(|c| Lit::IsNull(c.clone())).collect(),
                cols.iter().map(|c| Lit::NotNull(c.clone())).collect(),
            ],
        });
    }
    out
}

/// The top-level conjuncts of `n`.
fn conjuncts(n: Option<&ast::Node>) -> Vec<Option<&ast::Node>> {
    match n {
        Some(ast::Node::BoolExpr(b)) if b.boolop == ast::BoolExprType::AndExpr => {
            b.args.iter().flat_map(|a| conjuncts(a.as_ref())).collect()
        }
        _ => vec![n],
    }
}

/// `n` read not FALSE as a conjunction of clauses (each an OR of AND-arms,
/// see [`dnf`]): an AND is each of its arms; a CASE whose results but one
/// are constants is `(P AND R1 AND R2) OR Q` — the guard `P` of the one,
/// `Q` the other ways — so `(P OR Q) AND (R1 OR Q) AND (R2 OR Q)`; a call
/// of a `LANGUAGE sql` function, its body. What doesn't split is one
/// clause, as [`dnf`] reads it (none, past its size).
fn cnf(n: Option<&ast::Node>, cx: &Cx<'_>) -> Vec<Vec<Vec<Lit>>> {
    use ast::BoolExprType as B;
    match n {
        Some(ast::Node::BoolExpr(b)) if b.boolop == B::AndExpr => {
            b.args.iter().flat_map(|a| cnf(a.as_ref(), cx)).collect()
        }
        Some(ast::Node::CaseExpr(c)) if c.arg.is_none() => {
            case_cnf(c, cx).unwrap_or_else(|| dnf(n, true, cx).into_iter().collect())
        }
        Some(ast::Node::FuncCall(f)) => match inline_cnf(f, cx) {
            Some(clauses) => clauses,
            None => dnf(n, true, cx).into_iter().collect(),
        },
        _ => dnf(n, true, cx).into_iter().collect(),
    }
}

/// A searched CASE with one result that isn't a constant (see [`cnf`]).
fn case_cnf(c: &ast::CaseExpr, cx: &Cx<'_>) -> Option<Vec<Vec<Vec<Lit>>>> {
    let constant = |n: &ast::Node| matches!(n, ast::Node::AConst(_));
    let mut whens = Vec::new();
    for arg in &c.args {
        let Some(ast::Node::CaseWhen(w)) = arg.as_ref() else {
            return None;
        };
        whens.push((w.expr.as_ref()?, w.result.as_ref()?));
    }
    let default = c.defresult.as_ref();
    let open: Vec<usize> = whens
        .iter()
        .enumerate()
        .filter(|(_, (_, r))| !constant(r))
        .map(|(i, _)| i)
        .collect();
    let default_open = default.is_some_and(|d| !constant(d));
    // A WHEN taken is TRUE, whatever the reading of the CASE is.
    let taken_cx = Cx { exact: true, ..*cx };
    // `P`: the guard of the one non-constant result, `Q`: every other way.
    let (guard, rest, result) = match (open.as_slice(), default_open) {
        ([i], false) => {
            let mut none_before = vec![Vec::new()];
            let mut q: Vec<Vec<Lit>> = Vec::new();
            let mut p = None;
            for (j, &(w, r)) in whens.iter().enumerate() {
                let taken = product(&none_before, &dnf(Some(w), true, &taken_cx)?)?;
                if j == *i {
                    p = Some(taken);
                } else {
                    q = either(q, product(&taken, &dnf(Some(r), true, cx)?)?)?;
                }
                none_before = product(&none_before, &dnf(Some(w), false, &cx.plain())?)?;
            }
            let d = match default {
                Some(d) => dnf(Some(d), true, cx)?,
                // A missing ELSE is NULL: no way for the CASE to be not
                // FALSE (an exact reading, TRUE) through it.
                None if cx.exact => Vec::new(),
                None => vec![Vec::new()],
            };
            q = either(q, product(&none_before, &d)?)?;
            (p?, q, whens[*i].1)
        }
        ([], true) => {
            let mut none_before = vec![Vec::new()];
            let mut q: Vec<Vec<Lit>> = Vec::new();
            for &(w, r) in &whens {
                let taken = product(&none_before, &dnf(Some(w), true, &taken_cx)?)?;
                q = either(q, product(&taken, &dnf(Some(r), true, cx)?)?)?;
                none_before = product(&none_before, &dnf(Some(w), false, &cx.plain())?)?;
            }
            (none_before, q, default?)
        }
        _ => return None,
    };
    let mut out = vec![either(guard, rest.clone())?];
    for clause in cnf(Some(result), cx) {
        out.push(either(clause, rest.clone())?);
    }
    Some(out)
}

/// A call of a `LANGUAGE sql` function of one expression (the one the
/// constraint resolved to when created, see [`TrustedNodes::calls`]): its
/// body read over what the arguments are about, with what the body
/// resolves to, as clauses. A STRICT one is also NULL — neither FALSE nor
/// TRUE — for a NULL argument. `None` when the call isn't one, or past a
/// depth.
fn inline_cnf(f: &ast::FuncCall, cx: &Cx<'_>) -> Option<Vec<Vec<Vec<Lit>>>> {
    let snapshot = cx.snapshot;
    if cx.depth >= MAX_INLINE_DEPTH {
        return None;
    }
    let oid = cx.trust.call(f.location)?;
    if snapshot.procs_with_config.contains(&oid) {
        return None;
    }
    let proc = snapshot.pg_proc.get(&oid)?;
    let body = snapshot.inline_sql_bodies.get(&oid)?;
    let trust = crate::expr::inline::cached_body_trust(snapshot, oid)?;
    if f.args.len() != proc.proargtypes.len()
        || f.args
            .iter()
            .any(|a| matches!(a.as_ref(), Some(ast::Node::NamedArgExpr(_))))
    {
        return None;
    }
    let names: Vec<&String> = proc
        .proargnames
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            proc.proargmodes.get(*i).is_none_or(|m| {
                matches!(
                    m,
                    crate::pg_catalog::ArgMode::In
                        | crate::pg_catalog::ArgMode::InOut
                        | crate::pg_catalog::ArgMode::Variadic
                )
            })
        })
        .map(|(_, n)| n)
        .collect();
    let mut env = HashMap::new();
    let mut strict_nulls: Vec<Vec<Lit>> = Vec::new();
    for (i, arg) in f.args.iter().enumerate() {
        let s = cx.subject_of(arg.as_ref());
        if proc.proisstrict {
            strict_nulls.push(match &s {
                Some(s) => {
                    let name = s.name();
                    if !matches!(s, Subject::Column(_)) {
                        cx.subjects.borrow_mut().insert(name.clone(), s.clone());
                    }
                    vec![Lit::IsNull(name)]
                }
                None => vec![Lit::Other],
            });
        }
        let Some(s) = s else { continue };
        env.insert(format!("${}", i + 1), s.clone());
        if let Some(n) = names.get(i).filter(|n| !n.is_empty()) {
            env.insert((*n).clone(), s);
        }
    }
    let sub = Cx {
        is_composite: cx.is_composite,
        column_type: cx.column_type,
        snapshot,
        trust: &trust,
        subjects: cx.subjects,
        env: Some(&env),
        depth: cx.depth + 1,
        exact: cx.exact,
    };
    let mut clauses = cnf(body.as_ref(), &sub);
    if !strict_nulls.is_empty() {
        clauses = clauses
            .into_iter()
            .filter_map(|c| either(c, strict_nulls.clone()))
            .collect();
    }
    Some(clauses)
}

/// Every arm of `a` joined with every arm of `b`; `None` past
/// [`MAX_ARMS`].
fn product(a: &[Vec<Lit>], b: &[Vec<Lit>]) -> Option<Vec<Vec<Lit>>> {
    let mut out = Vec::new();
    for x in a {
        for y in b {
            out.push(x.iter().chain(y).cloned().collect());
        }
    }
    (out.len() <= MAX_ARMS).then_some(out)
}

/// Both arm lists; `None` past [`MAX_ARMS`].
fn either(mut a: Vec<Vec<Lit>>, b: Vec<Vec<Lit>>) -> Option<Vec<Vec<Lit>>> {
    a.extend(b);
    (a.len() <= MAX_ARMS).then_some(a)
}

/// One arm of one literal.
fn one(l: Lit) -> Vec<Vec<Lit>> {
    vec![vec![l]]
}

/// [`Lit::Atom`] for the boolean leaf `n` read `positive` — when it is
/// deterministic (see [`super::exprs::deterministic`]) and reads only
/// columns the reading can speak of. The key is the expression's text,
/// source locations dropped (see [`super::exprs::key`]), with the routines
/// its calls resolved to, prefixed with a character no column name has: two
/// constraints writing the same expression over the same routines share one
/// atom.
fn atom_lit(n: Option<&ast::Node>, positive: bool, cx: &Cx<'_>) -> Option<Lit> {
    let n = n?;
    let call = |f: &ast::FuncCall| cx.trust.call(f.location);
    if !super::exprs::deterministic(n, cx.snapshot, &call) || !cx.reads_known_columns(n) {
        return None;
    }
    // The routines its calls resolved to are part of what it is: the same
    // text over a routine re-created between two catalogs (or resolved to
    // another schema's) is another atom.
    let mut procs = Vec::new();
    for (node, _) in ast::Node::nodes(n) {
        if let typedpg_pg_query::NodeRef::FuncCall(f) = node {
            procs.push(cx.trust.call(f.location)?);
        }
    }
    let truth = match (cx.exact, positive) {
        (true, true) => Truth::True,
        (true, false) => Truth::False,
        (false, true) => Truth::NotFalse,
        (false, false) => Truth::NotTrue,
    };
    Some(Lit::Atom {
        key: format!("\u{3}atom:{}:{procs:?}", super::exprs::key(Some(n))),
        truth,
    })
}

/// The arms a reading of the boolean leaf `n` found, each also saying — when
/// an atom may be one ([`atom_lit`]) — what the reading says of its truth
/// value: an arm is a way for the leaf to be TRUE (not FALSE), so it cannot
/// hold without the leaf being so, and two constraints writing the leaf
/// then agree on it even where the reading half-reads it (`payload ? 'x'`
/// is TRUE for an array holding the key, which neither an object's field
/// nor its JSON type alone tells).
fn with_atom(
    n: Option<&ast::Node>,
    arms: Vec<Vec<Lit>>,
    positive: bool,
    cx: &Cx<'_>,
) -> Vec<Vec<Lit>> {
    let Some(atom) = atom_lit(n, positive, cx) else {
        return arms;
    };
    arms.into_iter()
        .map(|mut arm| {
            arm.push(atom.clone());
            arm
        })
        .collect()
}

/// [`atom_lit`], or else the one [`Lit::Other`] nothing is known of.
fn opaque(n: Option<&ast::Node>, positive: bool, cx: &Cx<'_>) -> Vec<Vec<Lit>> {
    match atom_lit(n, positive, cx) {
        Some(atom) => one(atom),
        None => one(Lit::Other),
    }
}

/// `n` not FALSE (`positive`) or not TRUE, as an OR of AND-arms — or a
/// weaker one, allowing more rows; `None` past [`MAX_ARMS`]. No arm: never;
/// one empty arm: always.
fn dnf(n: Option<&ast::Node>, positive: bool, cx: &Cx<'_>) -> Option<Vec<Vec<Lit>>> {
    use ast::BoolExprType as B;
    match n {
        Some(ast::Node::BoolExpr(b)) => match b.boolop {
            // Not FALSE: every arm not FALSE. Not TRUE: some arm not TRUE.
            B::AndExpr | B::OrExpr => {
                let and = b.boolop == B::AndExpr;
                let mut arms: Vec<Vec<Lit>> = if and == positive {
                    vec![Vec::new()]
                } else {
                    Vec::new()
                };
                for a in &b.args {
                    let sub = dnf(a.as_ref(), positive, cx)?;
                    arms = if and == positive {
                        product(&arms, &sub)?
                    } else {
                        either(arms, sub)?
                    };
                }
                Some(arms)
            }
            B::NotExpr => match b.args.as_slice() {
                [inner] => dnf(inner.as_ref(), !positive, cx),
                _ => Some(one(Lit::Other)),
            },
        },
        Some(ast::Node::AConst(c)) => {
            use typedpg_pg_query::ast::AConstValue;
            match c.val.as_ref() {
                // NULL is neither FALSE nor TRUE.
                _ if c.isnull && cx.exact => Some(Vec::new()),
                _ if c.isnull => Some(vec![Vec::new()]),
                Some(AConstValue::Boolean(v)) if v.boolval == positive => Some(vec![Vec::new()]),
                Some(AConstValue::Boolean(_)) => Some(Vec::new()),
                _ => Some(one(Lit::Other)),
            }
        }
        Some(ast::Node::CaseExpr(c)) => case_dnf(c, positive, cx),
        Some(ast::Node::BooleanTest(t)) => {
            use ast::BoolTestType as T;
            let Some(arg) = t.arg.as_ref() else {
                return Some(one(Lit::Other));
            };
            // `P IS TRUE` FALSE is `P` not TRUE, exactly; TRUE is `P`
            // TRUE, which `P` not FALSE stands in for (an exact reading
            // keeps TRUE; `P IS NOT FALSE` TRUE is `P` not FALSE, which it
            // doesn't).
            let keeps = matches!(t.booltesttype, T::IsTrue | T::IsFalse) == positive;
            let cx = &if keeps { *cx } else { cx.plain() };
            match t.booltesttype {
                T::IsTrue | T::IsNotFalse => dnf(Some(arg), positive, cx),
                T::IsFalse | T::IsNotTrue => dnf(Some(arg), !positive, cx),
                _ => Some(one(Lit::Other)),
            }
        }
        Some(ast::Node::AExpr(e)) if boolean_equality(e, cx) => {
            let (Some(l), Some(r)) = (e.lexpr.as_ref(), e.rexpr.as_ref()) else {
                return Some(one(Lit::Other));
            };
            // `P = Q` is NULL when either side is, else TRUE when they
            // agree: not FALSE when both are not FALSE or both not TRUE
            // (a NULL side is both), not TRUE when one is not FALSE and the
            // other not TRUE.
            let (lt, lf) = (dnf(Some(l), true, cx)?, dnf(Some(l), false, cx)?);
            let (rt, rf) = (dnf(Some(r), true, cx)?, dnf(Some(r), false, cx)?);
            let agree = either(product(&lt, &rt)?, product(&lf, &rf)?)?;
            let differ = either(product(&lt, &rf)?, product(&lf, &rt)?)?;
            let eq = crate::expr::extract_string_fields(&e.name).join(".") == "=";
            Some(if eq == positive { agree } else { differ })
        }
        _ => Some(atom(n, positive, cx)),
    }
}

/// `P = Q` / `P <> Q` between two conditions (the built-in `bool` ones).
fn boolean_equality(e: &ast::AExpr, cx: &Cx<'_>) -> bool {
    let op = crate::expr::extract_string_fields(&e.name).join(".");
    e.kind == ast::AExprKind::AexprOp
        && (op == "=" || op == "<>")
        && cx.trust.trusts(e.location, StrictNode::BuiltinCompare)
        && e.lexpr.as_ref().is_some_and(|n| is_condition(n, cx))
        && e.rexpr.as_ref().is_some_and(|n| is_condition(n, cx))
}

/// A boolean-valued expression: a test, a comparison, a boolean column.
fn is_condition(n: &ast::Node, cx: &Cx<'_>) -> bool {
    use typedpg_pg_query::ast::AConstValue;
    match n {
        ast::Node::BoolExpr(_) | ast::Node::NullTest(_) | ast::Node::BooleanTest(_) => true,
        ast::Node::AConst(c) => matches!(c.val, Some(AConstValue::Boolean(_))),
        ast::Node::AExpr(e) => {
            use ast::AExprKind as K;
            match e.kind {
                K::AexprOp => {
                    let op = crate::expr::extract_string_fields(&e.name).join(".");
                    matches!(op.as_str(), "=" | "<>" | "<" | "<=" | ">" | ">=")
                }
                K::AexprIn
                | K::AexprOpAny
                | K::AexprOpAll
                | K::AexprDistinct
                | K::AexprNotDistinct
                | K::AexprBetween
                | K::AexprNotBetween => true,
                _ => false,
            }
        }
        ast::Node::ColumnRef(_) => column_name(Some(n))
            .and_then(|c| (cx.column_type)(&c))
            .is_some_and(|t| cx.snapshot.unwrap_domain(t) == crate::pg_catalog::oid::BOOL),
        _ => false,
    }
}

/// A searched CASE (or a simple one over a column) with condition-valued
/// results: the first WHEN that is TRUE picks its result, the ELSE (an
/// omitted one is NULL) applies when none is. A WHEN being TRUE is read as
/// it being not FALSE (more rows).
fn case_dnf(c: &ast::CaseExpr, positive: bool, cx: &Cx<'_>) -> Option<Vec<Vec<Lit>>> {
    let test = c.arg.is_some().then(|| cx.subject(c.arg.as_ref()));
    let when_dnf = |when: &ast::CaseWhen, w: Option<&ast::Node>, pos: bool| {
        // A WHEN taken is TRUE (whatever reading the CASE is of); one not
        // taken is not TRUE.
        let cx = &if pos {
            Cx { exact: true, ..*cx }
        } else {
            cx.plain()
        };
        match &test {
            None => dnf(w, pos, cx),
            Some(None) => Some(one(Lit::Other)),
            // `test = value`, by the built-in `=` (resolved at the WHEN).
            Some(Some(_)) if !cx.trust.trusts(when.location, StrictNode::BuiltinCompare) => {
                Some(one(Lit::Other))
            }
            Some(Some(col)) => {
                // A call tree's value compares by the built-in `=`
                // [`StrictNode::StdCompare`] records alone.
                if cx.expr_name(col) && !cx.trust.trusts(when.location, StrictNode::StdCompare) {
                    return Some(one(Lit::Other));
                }
                let v = cx
                    .subject_type(col)
                    .and_then(|t| super::literal_for(w, t, cx.snapshot));
                Some(match v {
                    Some(v) => {
                        let p = ValPred::In(vec![v]);
                        // A WHEN taken is TRUE (an exact reading): the test
                        // is non-NULL.
                        let mut lits = Vec::new();
                        if cx.exact {
                            lits.push(Lit::NotNull(col.clone()));
                        }
                        lits.push(Lit::Val(col.clone(), if pos { p } else { p.negated() }));
                        vec![lits]
                    }
                    None => one(Lit::Other),
                })
            }
        }
    };
    let mut none_before: Vec<Vec<Lit>> = vec![Vec::new()];
    let mut out: Vec<Vec<Lit>> = Vec::new();
    for arg in &c.args {
        let Some(ast::Node::CaseWhen(w)) = arg.as_ref() else {
            return Some(one(Lit::Other));
        };
        if w.expr.is_none() || w.result.is_none() {
            return Some(one(Lit::Other));
        }
        let (cond, result) = (&w.expr, &w.result);
        let taken = product(&none_before, &when_dnf(w, cond.as_ref(), true)?)?;
        out = either(out, product(&taken, &dnf(result.as_ref(), positive, cx)?)?)?;
        none_before = product(&none_before, &when_dnf(w, cond.as_ref(), false)?)?;
    }
    let default = match c.defresult.as_ref() {
        Some(d) => dnf(Some(d), positive, cx)?,
        // A missing ELSE is NULL: not FALSE (not TRUE) either way, but
        // neither TRUE nor FALSE — an exact reading (see [`Cx::exact`])
        // admits no row for it.
        None if cx.exact => Vec::new(),
        None => vec![Vec::new()],
    };
    either(out, product(&none_before, &default)?)
}

/// A column a constraint names (bare, or qualified by its table).
fn column_name(n: Option<&ast::Node>) -> Option<String> {
    let Some(ast::Node::ColumnRef(c)) = n else {
        return None;
    };
    if c.fields
        .iter()
        .any(|f| matches!(f.as_ref(), Some(ast::Node::AStar(_))))
    {
        return None;
    }
    crate::expr::extract_string_fields(&c.fields)
        .last()
        .cloned()
}

/// `x ? 'k'` / `x ?& ARRAY['k', …]` (the built-in `jsonb_exists[_all]`):
/// TRUE when `x` holds the keys — for an object, that `x -> 'k'` isn't
/// NULL; an array holding the string `'k'` is TRUE too. So not FALSE:
/// `x` is NULL, not an object, or has the keys; not TRUE (one key): `x`
/// is NULL, not an object, or hasn't it.
fn json_key_atom(
    e: &ast::AExpr,
    op: &str,
    l: Option<&ast::Node>,
    r: Option<&ast::Node>,
    positive: bool,
    cx: &Cx<'_>,
) -> Option<Vec<Vec<Lit>>> {
    use crate::nonnull::{JsonbBuiltin as J, StrictNode as S};
    let keys: Vec<String> = match op {
        "?" if cx.trust.trusts(e.location, S::Jsonb(J::Exists)) => vec![string_constant(r)?],
        "?&" if positive && cx.trust.trusts(e.location, S::Jsonb(J::ExistsAll)) => {
            string_array_constant(r)?
        }
        _ => return None,
    };
    let x = cx.subject_of(l)?;
    let register = |s: Subject| {
        let name = s.name();
        if !matches!(s, Subject::Column(_)) {
            cx.subjects.borrow_mut().insert(name.clone(), s);
        }
        name
    };
    let ty = register(Subject::Typeof(Box::new(x.clone())));
    let fields: Vec<String> = keys
        .into_iter()
        .map(|k| register(Subject::Field(Box::new(x.clone()), k, false)))
        .collect();
    let x = register(x);
    let not_object = Lit::Val(ty, ValPred::NotIn(vec![json_type("object")]));
    let has = if positive {
        fields.into_iter().map(Lit::NotNull).collect()
    } else {
        fields.into_iter().map(Lit::IsNull).collect()
    };
    Some(vec![vec![Lit::IsNull(x)], vec![not_object], has])
}

/// The name `jsonb_typeof` gives a JSON type, as a text literal.
fn json_type(t: &str) -> Literal {
    Literal {
        text: t.to_owned(),
        kind: LitKind::String,
    }
}

/// `ARRAY['a', 'b']` (maybe cast to `text[]`) of string constants.
fn string_array_constant(n: Option<&ast::Node>) -> Option<Vec<String>> {
    match n? {
        ast::Node::TypeCast(tc) => string_array_constant(tc.arg.as_ref()),
        ast::Node::AArrayExpr(a) => a
            .elements
            .iter()
            .map(|n| string_constant(n.as_ref()))
            .collect(),
        _ => None,
    }
}

/// A literal (or arms of literals) for `n`, not FALSE (`positive`) or not
/// TRUE.
fn atom(n: Option<&ast::Node>, positive: bool, cx: &Cx<'_>) -> Vec<Vec<Lit>> {
    let scalar = |a: Option<&ast::Node>| cx.subject(a);
    let lit = |n: Option<&ast::Node>, c: &str| {
        cx.subject_type(c)
            .and_then(|t| super::literal_for(n, t, cx.snapshot))
    };
    // The literals of comparison `p` of `c` with constants as read: it is
    // NULL for a NULL `c`, so an exact reading also says `c` is non-NULL —
    // but `c <> ALL ('{}')` is TRUE even then.
    let cmp = |c: String, p: ValPred| -> Vec<Lit> {
        if cx.exact && !matches!(&p, ValPred::NotIn(vs) if vs.is_empty()) {
            vec![Lit::NotNull(c.clone()), Lit::Val(c, p)]
        } else {
            vec![Lit::Val(c, p)]
        }
    };
    let val = |c: String, p: ValPred| vec![cmp(c, if positive { p } else { p.negated() })];
    let all_null = |cols: &BTreeSet<String>| -> Vec<Vec<Lit>> {
        if cols.iter().any(|c| (cx.is_composite)(c)) {
            return one(Lit::Other);
        }
        vec![cols.iter().map(|c| Lit::IsNull(c.clone())).collect()]
    };
    let other = opaque(n, positive, cx);
    match n {
        // A boolean column used as a condition: `done` is `done = true`.
        Some(ast::Node::ColumnRef(_)) => match column_name(n) {
            Some(c) => val(c, ValPred::In(vec![Literal::boolean(true)])),
            None => other,
        },
        Some(ast::Node::NullTest(t)) => {
            if t.arg.is_none() {
                return other;
            }
            let arg = &t.arg;
            let is_null = match t.nulltesttype {
                ast::NullTestType::IsNull => true,
                ast::NullTestType::IsNotNull => false,
            };
            // `x IS NULL` is never NULL: not FALSE is TRUE, not TRUE FALSE.
            let null_wanted = is_null == positive;
            if let Some(c) = scalar(arg.as_ref()) {
                return one(if null_wanted {
                    Lit::IsNull(c)
                } else {
                    Lit::NotNull(c)
                });
            }
            // `coalesce(a, b) IS NOT NULL`: one of them is non-NULL.
            if let Some(ast::Node::CoalesceExpr(co)) = arg.as_ref() {
                let cols: Option<BTreeSet<String>> =
                    co.args.iter().map(|n| scalar(n.as_ref())).collect();
                if let Some(cols) = cols.filter(|c| !c.is_empty()) {
                    return if null_wanted {
                        all_null(&cols)
                    } else {
                        one(Lit::SomeNonNull(cols))
                    };
                }
            }
            other
        }
        Some(ast::Node::AExpr(e)) => {
            use ast::AExprKind as K;
            if let Some((args, lo, hi)) = super::null_count_bounds(e, cx.trust) {
                let cols: Option<BTreeSet<String>> =
                    args.iter().map(|a| column_name(a.as_ref())).collect();
                let Some(cols) = cols.filter(|c| !c.is_empty()) else {
                    return other;
                };
                // A column the reading can speak of (see [`Cx::reads_known_columns`]).
                if !cols.iter().all(|c| (cx.column_type)(c).is_some()) {
                    return other;
                }
                let m = cols.len() as i64;
                if args.len() as i64 != m {
                    return other;
                }
                return match (positive, lo, hi) {
                    (true, lo, _) if lo >= m => one(Lit::AllNonNull(cols)),
                    (true, lo, _) if lo >= 1 => one(Lit::SomeNonNull(cols)),
                    (true, _, 0) => all_null(&cols),
                    // Fewer than `lo` (and no upper bound): one is NULL, or
                    // all are.
                    (false, lo, hi) if hi >= m && lo == m => cols
                        .iter()
                        .map(|c| {
                            if (cx.is_composite)(c) {
                                vec![Lit::Other]
                            } else {
                                vec![Lit::IsNull(c.clone())]
                            }
                        })
                        .collect(),
                    (false, 1, hi) if hi >= m => all_null(&cols),
                    _ => other,
                };
            }
            let op = crate::expr::extract_string_fields(&e.name).join(".");
            if e.lexpr.is_none() || e.rexpr.is_none() {
                return other;
            }
            let (l, r) = (&e.lexpr, &e.rexpr);
            if let Some(arms) = json_key_atom(e, &op, l.as_ref(), r.as_ref(), positive, cx) {
                return with_atom(n, arms, positive, cx);
            }
            // Every comparison read below, as the built-in one: a
            // user-defined `=` may hold for different values.
            if !cx.trust.trusts(e.location, StrictNode::BuiltinCompare) {
                return other;
            }
            match e.kind {
                K::AexprOp => {
                    let (c, v, flipped) = match (scalar(l.as_ref()), scalar(r.as_ref())) {
                        (Some(c), None) => match lit(r.as_ref(), &c) {
                            Some(v) => (c, v, false),
                            None => return other,
                        },
                        (None, Some(c)) => match lit(l.as_ref(), &c) {
                            Some(v) => (c, v, true),
                            None => return other,
                        },
                        _ => return other,
                    };
                    // A call tree's value compares as an integer or a
                    // number only under the built-in comparison
                    // [`StrictNode::StdCompare`] records; another operator
                    // of the name, or float operands, may compare it
                    // otherwise.
                    if cx.expr_name(&c) && !cx.trust.trusts(e.location, StrictNode::StdCompare) {
                        return other;
                    }
                    let p = match op.as_str() {
                        "=" => ValPred::In(vec![v]),
                        "<>" => ValPred::NotIn(vec![v]),
                        o => match CmpOp::parse(o) {
                            Some(cmp) => ValPred::Cmp(if flipped { cmp.flipped() } else { cmp }, v),
                            None => return other,
                        },
                    };
                    val(c, p)
                }
                // A NULL in the list makes `IN` NULL rather than FALSE:
                // such a list says nothing.
                K::AexprIn => {
                    let (Some(c), Some(ast::Node::List(list))) = (scalar(l.as_ref()), r.as_ref())
                    else {
                        return other;
                    };
                    // `IN` is a disjunction of equalities over the same
                    // value: a call tree's value is read by comparisons
                    // (`StdCompare`) alone.
                    if cx.expr_name(&c) {
                        return other;
                    }
                    let Some(t) = cx.subject_type(&c) else {
                        return other;
                    };
                    match (
                        super::constants(
                            list.items.iter().map(Option::as_ref),
                            t,
                            false,
                            cx.snapshot,
                        ),
                        op.as_str(),
                    ) {
                        (Some(vs), "=") => val(c, ValPred::In(vs)),
                        (Some(vs), "<>") => val(c, ValPred::NotIn(vs)),
                        _ => other,
                    }
                }
                kind @ (K::AexprOpAny | K::AexprOpAll) => {
                    let Some(c) = scalar(l.as_ref()) else {
                        return other;
                    };
                    // As `IN`: an array comparison is no plain comparison
                    // of the value.
                    if cx.expr_name(&c) {
                        return other;
                    }
                    let Some(t) = cx.subject_type(&c) else {
                        return other;
                    };
                    match (
                        kind,
                        op.as_str(),
                        super::array_constants(r.as_ref(), t, false, cx.snapshot),
                    ) {
                        (K::AexprOpAny, "=", Some(vs)) => val(c, ValPred::In(vs)),
                        (K::AexprOpAll, "<>", Some(vs)) => val(c, ValPred::NotIn(vs)),
                        _ => other,
                    }
                }
                // `c IS DISTINCT FROM v` (never NULL): `c` is NULL, or
                // non-NULL and not `v`.
                kind @ (K::AexprDistinct | K::AexprNotDistinct) => {
                    let (c, v) = match (scalar(l.as_ref()), scalar(r.as_ref())) {
                        (Some(c), None) => match lit(r.as_ref(), &c) {
                            Some(v) => (c, v),
                            None => return other,
                        },
                        (None, Some(c)) => match lit(l.as_ref(), &c) {
                            Some(v) => (c, v),
                            None => return other,
                        },
                        _ => return other,
                    };
                    // An `IS DISTINCT FROM` is no strict comparison of the
                    // value; only the readings above take a call tree.
                    if cx.expr_name(&c) {
                        return other;
                    }
                    let distinct = (kind == K::AexprDistinct) == positive;
                    if distinct {
                        vec![
                            vec![Lit::IsNull(c.clone())],
                            vec![
                                Lit::NotNull(c.clone()),
                                Lit::Val(c, ValPred::NotIn(vec![v])),
                            ],
                        ]
                    } else {
                        vec![vec![
                            Lit::NotNull(c.clone()),
                            Lit::Val(c, ValPred::In(vec![v])),
                        ]]
                    }
                }
                // `c BETWEEN a AND b` is `c >= a AND c <= b`;
                // `BETWEEN SYMMETRIC` either way around
                // (`transformAExprBetweenSym`).
                kind @ (K::AexprBetween
                | K::AexprNotBetween
                | K::AexprBetweenSym
                | K::AexprNotBetweenSym) => {
                    let (Some(c), Some(ast::Node::List(list))) = (scalar(l.as_ref()), r.as_ref())
                    else {
                        return other;
                    };
                    // As a written comparison: between integer or numeric
                    // operands, by the built-in operator.
                    if cx.expr_name(&c) && !cx.trust.trusts(e.location, StrictNode::StdCompare) {
                        return other;
                    }
                    let (Some(a), Some(b)) = (
                        list.items.first().and_then(|n| lit(n.as_ref(), &c)),
                        list.items.get(1).and_then(|n| lit(n.as_ref(), &c)),
                    ) else {
                        return other;
                    };
                    let between = matches!(kind, K::AexprBetween | K::AexprBetweenSym) == positive;
                    let arm = |c: &str, lo: &Literal, hi: &Literal| {
                        let mut arm = cmp(c.to_owned(), ValPred::Cmp(CmpOp::Ge, lo.clone()));
                        arm.extend(cmp(c.to_owned(), ValPred::Cmp(CmpOp::Le, hi.clone())));
                        arm
                    };
                    match (between, kind) {
                        (true, K::AexprBetween | K::AexprNotBetween) => vec![arm(&c, &a, &b)],
                        (false, K::AexprBetween | K::AexprNotBetween) => vec![
                            cmp(c.clone(), ValPred::Cmp(CmpOp::Lt, a)),
                            cmp(c, ValPred::Cmp(CmpOp::Gt, b)),
                        ],
                        // Either order: `(c >= a AND c <= b) OR (c >= b AND
                        // c <= a)`, and the AND of the two negations.
                        (true, _) => vec![arm(&c, &a, &b), arm(&c, &b, &a)],
                        (false, _) => {
                            let low = vec![
                                cmp(c.clone(), ValPred::Cmp(CmpOp::Lt, a.clone())),
                                cmp(c.clone(), ValPred::Cmp(CmpOp::Gt, b.clone())),
                            ];
                            let high = vec![
                                cmp(c.clone(), ValPred::Cmp(CmpOp::Lt, b)),
                                cmp(c, ValPred::Cmp(CmpOp::Gt, a)),
                            ];
                            match product(&low, &high) {
                                Some(arms) => arms,
                                None => other,
                            }
                        }
                    }
                }
                _ => other,
            }
        }
        _ => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nonnull::LitKind;

    static NOTHING: fn(&str) -> bool = |_| false;
    static NO_VALUE: fn(&str) -> Option<Literal> = |_| None;
    static NO_PREDS: fn(&str) -> Vec<ValPred> = |_| Vec::new();

    /// Nothing of any column is known.
    fn unknowing() -> Knowledge<'static> {
        Knowledge {
            non_null: &NOTHING,
            null: &NOTHING,
            equals: &NO_VALUE,
            preds: &NO_PREDS,
        }
    }

    fn atom(key: &str, truth: Truth) -> Lit {
        Lit::Atom {
            key: key.to_owned(),
            truth,
        }
    }

    /// No constraints, no columns.
    fn none() -> RelationChecks {
        RelationChecks {
            clauses: Vec::new(),
            expr_clauses: Vec::new(),
            spaces: HashMap::new(),
            subjects: HashMap::new(),
            typeof_of: HashMap::new(),
            derived: DeriveMemo::default(),
        }
    }

    fn integer(text: &str) -> Literal {
        Literal {
            text: text.to_owned(),
            kind: LitKind::Integer,
        }
    }

    /// What is known of an atom contradicts what is required of it: the
    /// same expression read not FALSE is no FALSE (nor not TRUE), and
    /// another expression's atom says nothing of it.
    #[test]
    fn atoms_contradict_by_their_truth() {
        let checks = none();
        let k = unknowing();
        let mut s = Solved::default();
        // Nothing known of it refutes nothing.
        assert!(!checks.refuted(&atom("a", Truth::NotFalse), &k, &s));
        assert!(!checks.refuted(&atom("a", Truth::False), &k, &s));
        assert!(learn(&mut s, &atom("a", Truth::NotFalse)));
        // Not FALSE doesn't contradict itself, a FALSE does.
        assert!(!checks.refuted(&atom("a", Truth::NotFalse), &k, &s));
        assert!(checks.refuted(&atom("a", Truth::False), &k, &s));
        // Nor does not TRUE: both leave the expression NULL.
        assert!(learn(&mut s, &atom("a", Truth::NotTrue)));
        assert!(!checks.refuted(&atom("a", Truth::NotTrue), &k, &s));
        assert!(checks.refuted(&atom("a", Truth::True), &k, &s));
        // The key is the expression: another one's atom is another fact.
        assert!(!checks.refuted(&atom("b", Truth::False), &k, &s));
        assert!(!checks.refuted(&atom("b", Truth::True), &k, &s));
    }

    /// An arm's own never-NULL literals are assumed while its other
    /// literals are read: `n IS NOT NULL AND n < 1` can't hold of a row
    /// whose `n` is at least 1, while `n < 1` alone may be NULL. Two
    /// literals of one arm requiring opposite truths of one atom can't
    /// both hold either.
    #[test]
    fn an_arm_is_refuted_once_its_own_literals_are_assumed() {
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_migration("0001.sql", "CREATE TABLE t (n integer);")
            .unwrap();
        let mut checks = none();
        checks.spaces.insert(
            "n".to_owned(),
            Space::of(crate::pg_catalog::oid::INT4, None, &catalog),
        );
        let k = unknowing();
        let mut s = Solved::default();
        assert!(learn(
            &mut s,
            &Lit::Val("n".to_owned(), ValPred::Cmp(CmpOp::Ge, integer("1")))
        ));
        // `n IS NOT NULL AND n < 1` can't hold of a row whose `n` is at
        // least 1: the comparison is refuted once the arm says `n` is
        // non-NULL.
        let arm = [
            Lit::NotNull("n".to_owned()),
            Lit::Val("n".to_owned(), ValPred::Cmp(CmpOp::Lt, integer("1"))),
        ];
        assert!(checks.arm_refuted(&arm, &k, &s));
        // The same comparison alone might be NULL, so the arm may hold.
        let loose = [Lit::Val(
            "n".to_owned(),
            ValPred::Cmp(CmpOp::Lt, integer("1")),
        )];
        assert!(!checks.arm_refuted(&loose, &k, &s));
        // An arm requiring an atom to be FALSE can't also require it not
        // to be.
        let contradiction = [atom("e", Truth::False), atom("e", Truth::NotFalse)];
        assert!(checks.arm_refuted(&contradiction, &k, &s));
    }

    /// A leaf that may give another value each time it is evaluated — a
    /// call of a volatile function — is no atom: `CHECK (random() < 0.5)`
    /// says nothing another constraint's text can be matched with.
    #[test]
    fn a_volatile_leaf_is_no_atom() {
        use crate::ddl::tables::check_inherit::StoredExpr;
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_migration(
                "0001.sql",
                "CREATE TABLE t (
                    n integer,
                    CONSTRAINT t_v CHECK (random() < 0.5),
                    CONSTRAINT t_n CHECK (n > 0)
                );",
            )
            .unwrap();
        let relid = catalog
            .pg_class
            .values()
            .find(|c| c.relname == "t")
            .map(|c| c.oid)
            .expect("the table");
        let stored = |name: &str| {
            let con = catalog
                .pg_constraint
                .values()
                .find(|c| c.conname == name)
                .expect("the constraint");
            let def = catalog.check_defs.get(&con.oid).expect("resolved");
            let StoredExpr::Written(expr) = &def.expr else {
                panic!("a written expression");
            };
            (
                (**expr).clone().expect("an expression"),
                def.trusted.clone().expect("resolved"),
            )
        };
        let (volatile, volatile_trust) = stored("t_v");
        let (stable, stable_trust) = stored("t_n");
        let attrs = catalog.attributes_of(relid);
        let is_composite = |name: &str| {
            attrs
                .iter()
                .find(|a| a.attname == name)
                .is_none_or(|a| crate::coerce::is_complex(a.atttypid, &catalog))
        };
        let column_type = |name: &str| attrs.iter().find(|a| a.attname == name).map(|a| a.atttypid);
        let subjects = std::cell::RefCell::new(HashMap::new());
        let cx = Cx {
            is_composite: &is_composite,
            column_type: &column_type,
            snapshot: &catalog,
            trust: &volatile_trust,
            subjects: &subjects,
            env: None,
            depth: 0,
            exact: false,
        };
        assert_eq!(opaque(Some(&volatile), true, &cx), one(Lit::Other));
        let cx = Cx {
            trust: &stable_trust,
            ..cx
        };
        assert!(matches!(
            opaque(Some(&stable), true, &cx).as_slice(),
            [arm] if matches!(arm.as_slice(), [Lit::Atom { .. }])
        ));
    }
}
