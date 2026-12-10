//! The propositional side of the reasoning engine: a literal, the truth
//! values it speaks of, and the clause (an OR of AND-arms) it builds.

use std::collections::{BTreeSet, HashMap};

use crate::nonnull::ValPred;

use super::space::Space;

/// One literal of a constraint, over the table's column names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::nonnull) enum Lit {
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
    /// '[[:cntrl:]]'`), by its text (see [`super::read::opaque`]), with what the reading
    /// says of its truth value. It is never NULL itself, and says nothing
    /// of any column.
    Atom { key: String, truth: Truth },
    /// Anything else: never refuted, proves nothing.
    Other,
}

/// What a reading says of an opaque atom's boolean value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::nonnull) enum Truth {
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
pub(in crate::nonnull) struct TruthSet(u8);

impl TruthSet {
    const TRUE: u8 = 1;
    const FALSE: u8 = 2;
    const NULL: u8 = 4;
    /// Nothing is known of it.
    pub(in crate::nonnull) const ALL: TruthSet =
        TruthSet(TruthSet::TRUE | TruthSet::FALSE | TruthSet::NULL);

    pub(in crate::nonnull) fn of(truth: Truth) -> TruthSet {
        TruthSet(truth.mask())
    }

    pub(in crate::nonnull) fn intersect(self, other: TruthSet) -> TruthSet {
        TruthSet(self.0 & other.0)
    }

    pub(in crate::nonnull) fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// No truth value.
    pub(in crate::nonnull) const NONE: TruthSet = TruthSet(0);

    /// The truth value a ground evaluation gave (see
    /// [`super::solver::ClauseSet::ground_atoms`]).
    pub(in crate::nonnull) fn of_bool(value: Option<bool>) -> TruthSet {
        TruthSet(match value {
            Some(true) => TruthSet::TRUE,
            Some(false) => TruthSet::FALSE,
            None => TruthSet::NULL,
        })
    }

    pub(in crate::nonnull) fn union(self, other: TruthSet) -> TruthSet {
        TruthSet(self.0 | other.0)
    }

    /// Whether it leaves no value `truth` admits.
    pub(in crate::nonnull) fn contradicts(self, truth: Truth) -> bool {
        self.0 & truth.mask() == 0
    }
}

/// A conjunct of a constraint: an OR of AND-arms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Clause {
    pub(in crate::nonnull) arms: Vec<Vec<Lit>>,
}

impl Clause {
    /// The same, its arms read whole: an arm whose comparisons of one
    /// subject can't all hold of a value holds only of NULL (each is "NULL
    /// or …"), so it says the subject is NULL — and is impossible besides
    /// a literal saying it isn't.
    pub(in crate::nonnull) fn normalized(self, spaces: &HashMap<String, Space>) -> Clause {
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
    pub(in crate::nonnull) fn names(&self) -> impl Iterator<Item = &String> {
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
