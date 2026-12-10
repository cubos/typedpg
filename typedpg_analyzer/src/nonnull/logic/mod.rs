//! The reasoning engine: propositional literals over subjects, value
//! domains, and a solver.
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

mod lit;
pub(super) mod read;
mod solver;
mod space;

pub(crate) use self::solver::{ClauseSet, Knowledge};
pub(crate) use self::space::Space;

pub(crate) use self::lit::Clause;
pub(in crate::nonnull) use self::lit::Lit;
pub(in crate::nonnull) use self::read::{Cx, cnf, column_name, conjuncts, dnf};
pub(in crate::nonnull) use self::solver::DeriveMemo;
