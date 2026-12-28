//! The collation an expression's functions run under
//! (assign_collations_walker, parse_collate.c), as far as the evaluator
//! needs it: it computes under C, so it must know when that is the same.

use crate::expr::{DEFAULT_COLLATION, ExprType};
use crate::oid::{PgCollationOid, PgTypeOid};
use crate::pg_catalog::PgCatalog;

/// An expression's collation state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Collation {
    /// Its type isn't collatable.
    None,
    Known {
        oid: PgCollationOid,
        /// From a COLLATE clause.
        explicit: bool,
    },
    /// Conflicting, or not known here.
    Unknown,
}

/// `"C"` and `"POSIX"`.
const C: [u32; 2] = [950, 951];

impl Collation {
    pub(super) const C: Collation = Collation::Known {
        oid: PgCollationOid::new(C[0]).unwrap(),
        explicit: false,
    };

    /// The state of a value of type `t` with nothing else to say of it (a
    /// constant, a column of that type).
    pub(crate) fn of_type(interp: &PgCatalog, t: PgTypeOid) -> Collation {
        match interp.get_type(t).map(|t| t.typcollation) {
            Some(Some(oid)) => Collation::Known {
                oid,
                explicit: false,
            },
            Some(None) => Collation::None,
            None => Collation::Unknown,
        }
    }

    /// The state the inference gave an expression.
    pub(crate) fn of(interp: &PgCatalog, t: &ExprType) -> Collation {
        match (t.collation, t.no_collation) {
            (_, Some(_)) => Collation::Unknown,
            (Some(oid), None) => Collation::Known {
                oid,
                explicit: t.explicit_collation,
            },
            (None, None) => Collation::of_type(interp, t.type_oid),
        }
    }

    /// `merge_collation_state` of a node's inputs: what its function runs
    /// under.
    pub(super) fn merge(inputs: impl IntoIterator<Item = Collation>) -> Collation {
        let mut merged = Collation::None;
        for input in inputs {
            merged = match (merged, input) {
                (Collation::Unknown, _) | (_, Collation::Unknown) => return Collation::Unknown,
                (m, Collation::None) => m,
                (Collation::None, i) => i,
                (
                    m @ Collation::Known {
                        oid: a,
                        explicit: ea,
                    },
                    i @ Collation::Known {
                        oid: b,
                        explicit: eb,
                    },
                ) => match (ea, eb) {
                    (true, false) => m,
                    (false, true) => i,
                    _ if a == b => m,
                    (true, true) => return Collation::Unknown,
                    (false, false) if a == DEFAULT_COLLATION => i,
                    (false, false) if b == DEFAULT_COLLATION => m,
                    // A conflict, which an explicit collation may yet settle.
                    (false, false) => return Collation::Unknown,
                },
            };
        }
        merged
    }

    /// The state of a node of type `t` over inputs of state `self`.
    pub(super) fn of_result(self, interp: &PgCatalog, t: Option<PgTypeOid>) -> Collation {
        let Some(t) = t else {
            return Collation::Unknown;
        };
        match (Collation::of_type(interp, t), self) {
            (Collation::None, _) => Collation::None,
            (own, Collation::None) => own,
            (_, inputs) => inputs,
        }
    }

    pub(super) fn is_c(self) -> bool {
        matches!(self, Collation::Known { oid, .. } if C.contains(&oid.get()))
    }

    /// Whether equality under it is equality of the bytes (as it always is
    /// under a database's default collation).
    pub(super) fn is_deterministic(self, interp: &PgCatalog) -> bool {
        match self {
            Collation::None => true,
            Collation::Known { oid, .. } => {
                oid == DEFAULT_COLLATION
                    || interp
                        .pg_collation
                        .get(&oid)
                        .is_some_and(|c| c.collisdeterministic)
            }
            Collation::Unknown => false,
        }
    }
}
