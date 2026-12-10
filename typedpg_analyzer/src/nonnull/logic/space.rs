//! A column's value space: the values its type lets it hold, and how two
//! constants compare in it.

use std::collections::BTreeSet;

use crate::nonnull::{CmpOp, LitKind, Literal, ValPred};
use crate::oid::PgTypeOid;
use crate::pg_catalog::PgCatalog;
use crate::refine::IntRange;
use crate::refine_bounds::{Num, OrdBound, OrdKind, OrdPoint, OrdRange};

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
    /// range or bounds, see [`Space::with_refinement`]), in the space's
    /// order (see [`Space::order`]).
    known: Option<OrdRange>,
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
    Ord(OrdKind),
}

/// A constant's value, in its space (ordered, see [`Space::ordered`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    Int(i128),
    Bool(bool),
    Str(String),
    Ord(OrdPoint),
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
        if let Some(kind) = OrdKind::of(base, snapshot) {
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
        s.known = match s.kind {
            SpaceKind::Int => r.int_bounds().map(|range| OrdRange::of_ints(&range)),
            SpaceKind::Ord(kind) => r.bounds.filter(|b| b.kind == kind),
            _ => None,
        };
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

    /// Whether a non-NULL value satisfying every one of `preds` can only be
    /// one value (or none: no row has one): its candidates
    /// ([`Space::candidates`]) are all the same value.
    pub(crate) fn single_value(&self, preds: &[ValPred]) -> bool {
        self.candidates(preds)
            .is_some_and(|cs| match cs.split_first() {
                None => true,
                Some((first, rest)) => rest.iter().all(|x| x == first || self.same(x, first)),
            })
    }

    fn value(&self, l: &Literal) -> Option<Value> {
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

    /// Literal `l` as a value the ground evaluator computes with
    /// ([`crate::nonnull::subst::Val`]): an integer, a boolean, or a string
    /// whose equal values are the same text (an enum, text under a
    /// deterministic collation). `None` for anything else.
    pub(in crate::nonnull) fn ground_value(
        &self,
        l: &Literal,
    ) -> Option<crate::nonnull::subst::Val> {
        use crate::nonnull::subst::Val;
        match self.value(l)? {
            Value::Int(i) => i64::try_from(i).ok().map(Val::Int),
            Value::Bool(b) => Some(Val::Bool(b)),
            Value::Str(s) if self.distinct_strings => Some(Val::Text(s)),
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

    /// The order of an integer or ordered space, as [`OrdRange`]s count
    /// it: an integer is the `numeric` number (see [`OrdRange::of_ints`]).
    fn order(&self) -> Option<OrdKind> {
        match self.kind {
            SpaceKind::Int => Some(OrdKind::Numeric),
            SpaceKind::Ord(kind) => Some(kind),
            _ => None,
        }
    }

    /// `l`'s point in the space's order (see [`Space::order`]).
    fn ordered(&self, l: &Literal) -> Option<OrdPoint> {
        match (self.kind, self.value(l)?) {
            (SpaceKind::Int, Value::Int(i)) => Some(OrdPoint::Finite(Num::int(i))),
            (SpaceKind::Ord(_), Value::Ord(p)) => Some(p),
            _ => None,
        }
    }

    /// The values `op v` leaves, in the space's order.
    fn cmp_range(&self, op: CmpOp, v: OrdPoint) -> Option<OrdRange> {
        let bound = Some(OrdBound {
            point: v,
            inclusive: matches!(op, CmpOp::Ge | CmpOp::Le),
        });
        let (lo, hi) = match op {
            CmpOp::Gt | CmpOp::Ge => (bound, None),
            CmpOp::Lt | CmpOp::Le => (None, bound),
        };
        Some(OrdRange {
            kind: self.order()?,
            lo,
            hi,
        })
    }

    /// Whether a non-NULL value `x` surely lies outside the known bounds.
    fn outside_known(&self, x: &Literal) -> bool {
        let Some(x) = self.ordered(x) else {
            return false;
        };
        self.known.is_some_and(|k| !k.contains(x))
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
    pub(in crate::nonnull) fn candidates(&self, preds: &[ValPred]) -> Option<Vec<Literal>> {
        let mut cands = self.domain.clone();
        // An integer between two near bounds is one of the few between.
        if cands.is_none()
            && let Some(IntRange {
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
    pub(crate) fn bounds(&self, preds: &[ValPred]) -> Option<IntRange> {
        if self.kind != SpaceKind::Int || !self.integral {
            return None;
        }
        self.range(preds).map(OrdRange::ints)
    }

    /// The bounds the ordering comparisons and value lists among `preds`
    /// leave a non-NULL `numeric`, `date`, `timestamp` or `timestamptz`
    /// column, in the type's order (`None` for a space of another kind).
    pub(crate) fn ord_bounds(&self, preds: &[ValPred]) -> Option<OrdRange> {
        let SpaceKind::Ord(_) = self.kind else {
            return None;
        };
        self.range(preds)
    }

    /// The bounds the ordering comparisons and value lists among `preds`
    /// leave a non-NULL column of an integer or ordered space, in its
    /// order (an integer space's [closed](Space::closed)).
    fn range(&self, preds: &[ValPred]) -> Option<OrdRange> {
        let kind = self.order()?;
        let mut r = OrdRange::unbounded(kind);
        for p in or_last(preds) {
            let b = match p {
                ValPred::Cmp(op, v) => {
                    let Some(v) = self.ordered(v) else { continue };
                    self.closed(self.cmp_range(*op, v)?)
                }
                ValPred::In(vs) => {
                    let points: Option<Vec<_>> = vs.iter().map(|v| self.ordered(v)).collect();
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
                        .filter_map(|arm| self.range(arm))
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

    /// The interval the ordering comparisons among `preds` leave a
    /// non-NULL column, within its known bounds: whether it is surely
    /// empty.
    fn interval_empty<'p>(&self, preds: impl IntoIterator<Item = &'p ValPred>) -> bool {
        self.order().is_some() && self.interval(preds).is_none()
    }

    /// The interval the ordering comparisons among `preds` leave a
    /// non-NULL column of an integer or ordered space, within its known
    /// bounds; `None` when it is surely empty. An OR of conditions
    /// ([`ValPred::AnyOf`]) leaves the hull of what each of its arms leaves
    /// of that interval.
    fn interval<'p>(&self, preds: impl IntoIterator<Item = &'p ValPred>) -> Option<OrdRange> {
        let mut acc = self.known.unwrap_or(OrdRange::unbounded(self.order()?));
        let mut ors: Vec<&Vec<Vec<ValPred>>> = Vec::new();
        for p in preds {
            match p {
                ValPred::Cmp(op, v) => {
                    let Some(v) = self.ordered(v) else { continue };
                    acc = acc.meet(&self.cmp_range(*op, v)?);
                }
                ValPred::AnyOf(arms) => ors.push(arms),
                ValPred::In(_) | ValPred::NotIn(_) => {}
            }
        }
        let mut acc = self.normalized(acc)?;
        for arms in ors {
            let mut hull: Option<OrdRange> = None;
            for arm in arms {
                let Some(i) = self.interval(arm) else {
                    continue;
                };
                let Some(i) = self.normalized(i.meet(&acc)) else {
                    continue;
                };
                hull = Some(match hull {
                    None => i,
                    Some(h) => h.hull(&i)?,
                });
            }
            // No arm can hold.
            acc = hull?;
        }
        Some(acc)
    }

    /// `r` with an integer space's open bounds closed: no value lies
    /// strictly between two consecutive integers, so `x > 1` is `x >= 2`
    /// (a bound with no integer past it is dropped).
    fn closed(&self, mut r: OrdRange) -> OrdRange {
        if self.integral {
            let step = |b: Option<OrdBound>, d: i128| match b {
                Some(OrdBound {
                    point: OrdPoint::Finite(n),
                    inclusive: false,
                }) => n
                    .to_integer()
                    .and_then(|v| v.checked_add(d))
                    .map(|v| OrdBound {
                        point: OrdPoint::Finite(Num::int(v)),
                        inclusive: true,
                    }),
                b => b,
            };
            r.lo = step(r.lo, 1);
            r.hi = step(r.hi, -1);
        }
        r
    }

    /// `r` [closed](Space::closed); `None` when it is empty.
    fn normalized(&self, r: OrdRange) -> Option<OrdRange> {
        let r = self.closed(r);
        (!r.is_empty()).then_some(r)
    }

    /// Whether `preds` (what holds of a non-NULL column) can't all hold.
    pub(crate) fn contradictory(&self, preds: &[ValPred]) -> bool {
        self.candidates(preds).is_some_and(|c| c.is_empty()) || self.interval_empty(preds)
    }

    /// Whether `p` surely fails for a non-NULL column satisfying `preds`.
    pub(in crate::nonnull) fn refutes(&self, preds: &[ValPred], p: &ValPred) -> bool {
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
