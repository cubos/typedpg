//! The solver: what a clause set proves of the row a query describes.

use std::borrow::Cow;

use std::collections::{BTreeSet, HashMap, HashSet};
use typedpg_pg_query::ast;

use crate::nonnull::{Col, Facts, Literal, ValPred};
use crate::oid::PgTypeOid;
use crate::pg_catalog::PgCatalog;

use super::lit::{Clause, Lit, Truth, TruthSet};
use super::read::{Ground, MAX_ARMS, Subject};
use super::space::Space;

/// The CHECK constraints of one relation (and the ones PG implies).
#[derive(Debug, Clone, Default)]
pub(crate) struct ClauseSet {
    pub(in crate::nonnull) clauses: Vec<Clause>,
    /// The clauses about expression subjects (see [`Subject`]): read only
    /// for the facts about expressions they prove, after the columns'.
    pub(in crate::nonnull) expr_clauses: Vec<Clause>,
    /// How each column's values compare with constants.
    pub(in crate::nonnull) spaces: HashMap<String, Space>,
    /// The expression subjects literals name (see [`Subject`]).
    pub(in crate::nonnull) subjects: HashMap<String, Subject>,
    /// The subject a `jsonb_typeof(x)` subject is of, by name: non-NULL
    /// as `x` is.
    pub(in crate::nonnull) typeof_of: HashMap<String, String>,
    /// What [`Self::derive`] returned before (see [`DeriveMemo`]).
    pub(in crate::nonnull) derived: DeriveMemo,
    /// The opaque atoms that can be evaluated once the columns they read
    /// hold a few known values, by key (see [`Self::ground_atoms`]).
    pub(in crate::nonnull) grounds: HashMap<String, Ground>,
}

/// What [`ClauseSet::derive`] returned for a FROM entry, with every
/// answer of the [`Knowledge`] it read on the way. `derive` is a function
/// of the constraints, the alias and those answers alone, so a call whose
/// knowledge gives the same answers to the same questions returns the
/// same facts. A query recomputes what its constraints prove each time it
/// learns something (a WHERE, each WHEN, each join), mostly about other
/// columns: the solver need not run again then. Shared by the clones of
/// one relation's checks (the catalog keeps them, so every query of the
/// catalog reads them).
#[derive(Clone, Default)]
pub(in crate::nonnull) struct DeriveMemo(DeriveMemoMap);

/// The results [`DeriveMemo`] keeps: per alias, with the questions each
/// answered.
type DeriveMemoMap =
    std::sync::Arc<std::sync::Mutex<HashMap<String, Vec<(KnowledgeTrace, crate::nonnull::Facts)>>>>;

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

/// The most values a column is split into cases over.
const MAX_CASES: usize = 8;

/// The most combinations of the values the columns an opaque atom reads may
/// hold that [`ClauseSet::ground_atoms`] evaluates it over.
const MAX_COMBINATIONS: usize = 64;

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

impl ClauseSet {
    /// The checks `clauses` (over the columns `attrs` and the expression
    /// `subjects` they name) make up, the ones about expression subjects
    /// kept apart for the facts about expressions they prove.
    pub(in crate::nonnull) fn assemble(
        snapshot: &PgCatalog,
        attrs: &[crate::pg_catalog::PgAttribute],
        column_type: &dyn Fn(&str) -> Option<PgTypeOid>,
        clauses: Vec<Clause>,
        subjects: HashMap<String, Subject>,
    ) -> ClauseSet {
        Self::assembled(snapshot, attrs, column_type, clauses, subjects, true)
    }

    /// [`Self::assemble`], keeping every clause — `split_expressions`
    /// false — among the ones [`Self::solve`] reads (an implication has no
    /// use for the facts about expressions, only for whether any row can
    /// satisfy the clauses).
    pub(in crate::nonnull) fn assembled(
        snapshot: &PgCatalog,
        attrs: &[crate::pg_catalog::PgAttribute],
        column_type: &dyn Fn(&str) -> Option<PgTypeOid>,
        clauses: Vec<Clause>,
        subjects: HashMap<String, Subject>,
        split_expressions: bool,
    ) -> ClauseSet {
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
        ClauseSet {
            clauses,
            expr_clauses,
            spaces,
            subjects,
            typeof_of,
            derived: DeriveMemo::default(),
            grounds: HashMap::new(),
        }
    }

    /// This clause set with the atoms of `grounds` evaluable (see
    /// [`Self::ground_atoms`]).
    pub(in crate::nonnull) fn with_grounds(
        mut self,
        grounds: HashMap<String, Ground>,
    ) -> ClauseSet {
        self.grounds = grounds;
        self
    }
    /// The constraints over the columns of a relation exposing column `c`
    /// as `rename(c)` (a view's plain columns): one it doesn't expose gets
    /// a name no column has, so nothing is known of it.
    pub(crate) fn renamed(&self, rename: impl Fn(&str) -> Option<String>) -> ClauseSet {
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
        ClauseSet {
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
            // Its atoms keep their keys, its subjects take their new names;
            // their columns are renamed.
            grounds: self
                .grounds
                .iter()
                .map(|(key, g)| {
                    let refs = g
                        .refs
                        .iter()
                        .map(|(fields, n)| (fields.clone(), column(n)))
                        .collect();
                    let key = match self.subjects.get(key) {
                        Some(subject) => subject.renamed(&column).name(),
                        None => key.clone(),
                    };
                    (key, Ground { refs, ..g.clone() })
                })
                .collect(),
        }
    }

    /// This clause set with its opaque atoms ([`Lit::Atom`]) made the row
    /// `row`'s own: an atom's key is its expression's text, which names no
    /// entry, so two entries' constraints writing the same text would
    /// otherwise share one truth value although they are about different
    /// rows (see `NullabilityContext::derive_joint`).
    pub(crate) fn with_row_atoms(mut self, row: &str) -> ClauseSet {
        let tag = |cl: &mut Clause| {
            for arm in &mut cl.arms {
                for l in arm.iter_mut() {
                    if let Lit::Atom { key, .. } = l {
                        *key = format!("{key}\u{4}{row}");
                    }
                }
            }
        };
        self.clauses.iter_mut().for_each(tag);
        self.expr_clauses.iter_mut().for_each(tag);
        let subjects = &self.subjects;
        self.grounds = std::mem::take(&mut self.grounds)
            .into_iter()
            .map(|(key, g)| match subjects.contains_key(&key) {
                true => (key, g),
                false => (format!("{key}\u{4}{row}"), g),
            })
            .collect();
        self.derived = DeriveMemo::default();
        self
    }

    /// This clause set with `other`'s clauses, spaces and subjects added.
    /// Their names are qualified (`alias\u{4}column`, see
    /// `crate::nonnull::joint_name`), so they can't collide. The copy starts
    /// without [`DeriveMemo`].
    pub(crate) fn merge(mut self, other: ClauseSet) -> ClauseSet {
        self.clauses.extend(other.clauses);
        self.expr_clauses.extend(other.expr_clauses);
        self.spaces.extend(other.spaces);
        self.subjects.extend(other.subjects);
        self.typeof_of.extend(other.typeof_of);
        self.grounds.extend(other.grounds);
        self.derived = DeriveMemo::default();
        self
    }

    /// How many clauses [`Self::solve`] reads (the constraints' and the
    /// expression subjects').
    pub(crate) fn clause_count(&self) -> usize {
        self.clauses.len() + self.expr_clauses.len()
    }

    /// This clause set with `extra` — clauses a qual TRUE for the row reads
    /// of its columns (see `crate::nonnull::qual_clauses`) — added to what
    /// the constraints say.
    ///
    /// A literal about an expression subject ([`Subject`]) this set doesn't
    /// know stays as it is only when the set already reads that subject
    /// (some constraint names it, so its [`Space`] and meaning are here);
    /// otherwise nothing of it is known here, and it becomes [`Lit::Other`]
    /// — a weaker clause. A clause left with no other literal is dropped.
    /// The clauses are normalized against this set's spaces and split like
    /// the constraints' own: one about an expression subject is read for the
    /// facts about expressions, after the columns', and proves no column.
    /// The copy starts without [`DeriveMemo`]: what was derived before was
    /// derived without `extra`.
    pub(crate) fn with_clauses(
        &self,
        extra: impl IntoIterator<Item = Clause>,
    ) -> Cow<'_, ClauseSet> {
        let mut added: Vec<Clause> = Vec::new();
        for clause in extra {
            let clause = self.known_subjects(clause).normalized(&self.spaces);
            // No arm: FALSE, a row no constraint allows. Otherwise only a
            // clause saying something of a column or a known subject is
            // knowledge; the rest proves nothing.
            if !clause.arms.is_empty()
                && !clause
                    .arms
                    .iter()
                    .any(|arm| arm.iter().any(|l| !matches!(l, Lit::Other)))
            {
                continue;
            }
            if !added.contains(&clause) {
                added.push(clause);
            }
        }
        if added.is_empty() {
            return Cow::Borrowed(self);
        }
        let mut set = self.clone();
        let (expr, columns): (Vec<Clause>, Vec<Clause>) = added
            .into_iter()
            .partition(|c| c.names().any(|n| set.subjects.contains_key(n)));
        set.clauses.extend(columns);
        set.expr_clauses.extend(expr);
        set.derived = DeriveMemo::default();
        Cow::Owned(set)
    }

    /// `clause` with every literal about an expression subject this set
    /// doesn't know replaced by [`Lit::Other`].
    fn known_subjects(&self, clause: Clause) -> Clause {
        // Subject names start with a character no column name has (see
        // `Subject::name`): a plain column name is the entry's own, and
        // this set knows it (its space is here).
        let unknown = |l: &Lit| -> bool {
            let foreign = |c: &String| c.starts_with('\u{2}') && !self.subjects.contains_key(c);
            match l {
                Lit::NotNull(c) | Lit::IsNull(c) | Lit::Val(c, _) => foreign(c),
                Lit::SomeNonNull(cs) | Lit::AllNonNull(cs) => cs.iter().any(foreign),
                Lit::Atom { .. } | Lit::Other => false,
            }
        };
        Clause {
            arms: clause
                .arms
                .into_iter()
                .map(|arm| {
                    arm.into_iter()
                        .map(|l| if unknown(&l) { Lit::Other } else { l })
                        .collect()
                })
                .collect(),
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
        self.solve_in(k, assume, None)
    }

    /// [`Self::solve`], evaluating the opaque atoms it can when `snapshot`
    /// is given (see [`Self::ground_atoms`]).
    fn solve_in(
        &self,
        k: &Knowledge<'_>,
        assume: Option<(&str, &Literal)>,
        snapshot: Option<&PgCatalog>,
    ) -> Solved {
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
        // An atom evaluated can settle a clause, whose learning can let
        // another atom be: a few rounds.
        for _ in 0..=self.grounds.len().min(8) {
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
            match snapshot {
                Some(snapshot) if !self.grounds.is_empty() => {
                    if !self.ground_atoms(k, &mut s, snapshot) {
                        break;
                    }
                }
                _ => break,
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

    /// Evaluate the opaque atoms whose columns hold a few known values
    /// (see [`Ground`]): each column read is one of the values what is
    /// known of it leaves ([`Space::candidates_of`] of its predicates), or
    /// NULL — only NULL when known so, NULL besides unless known non-NULL.
    /// Over every combination of them (at most [`MAX_COMBINATIONS`]) the
    /// leaf is evaluated as PostgreSQL would
    /// ([`crate::nonnull::subst::Eval`], over a stored expression: by the
    /// routines its calls resolved to, nothing resolved by name), and the
    /// truth values it takes are what the atom can be. One combination it
    /// can't evaluate leaves the atom alone. Whether something was learned.
    fn ground_atoms(&self, k: &Knowledge<'_>, s: &mut Solved, snapshot: &PgCatalog) -> bool {
        use crate::nonnull::subst::{Eval, Val};
        let mut changed = false;
        'atoms: for (key, ground) in &self.grounds {
            // An expression subject's value, rather than an atom's truth.
            let subject = self.subjects.contains_key(key);
            // Evaluated even when the clauses already say its value: what
            // they say may be the hypothesis a question assumes (`NOT E`
            // TRUE), which the evaluation then refutes.
            let known = s.atoms.get(key).copied().unwrap_or(TruthSet::ALL);
            if !subject && known.is_empty() {
                continue;
            }
            let mut choices: Vec<(&str, Vec<Val>)> = Vec::new();
            for (_, name) in &ground.refs {
                if choices.iter().any(|(n, _)| n == name) {
                    continue;
                }
                let vals = if (k.null)(name) || s.null.contains(name) {
                    vec![Val::Null]
                } else {
                    let space = self.space_ref(name);
                    let Some(candidates) = space.candidates_of(&self.preds_of(name, k, s)) else {
                        continue 'atoms;
                    };
                    let Some(mut vals) = candidates
                        .iter()
                        .map(|l| space.ground_value(l))
                        .collect::<Option<Vec<Val>>>()
                    else {
                        continue 'atoms;
                    };
                    if !self.non_null(name, k, s) {
                        vals.push(Val::Null);
                    }
                    vals
                };
                choices.push((name, vals));
            }
            if choices
                .iter()
                .try_fold(1usize, |n, (_, vals)| n.checked_mul(vals.len()))
                .is_none_or(|n| n == 0 || n > MAX_COMBINATIONS)
            {
                continue;
            }
            let mut found = TruthSet::NONE;
            let mut values: Vec<Literal> = Vec::new();
            let (mut null, mut non_null) = (false, false);
            let mut index = vec![0usize; choices.len()];
            loop {
                let column = |node: &ast::Node| -> Val {
                    let ast::Node::ColumnRef(c) = node else {
                        return Val::Unknown;
                    };
                    let fields = crate::expr::extract_string_fields(&c.fields);
                    let Some((_, name)) = ground.refs.iter().find(|(f, _)| *f == fields) else {
                        return Val::Unknown;
                    };
                    choices
                        .iter()
                        .zip(&index)
                        .find(|((n, _), _)| n == name)
                        .map_or(Val::Unknown, |((_, vals), &i)| vals[i].clone())
                };
                let value = Eval {
                    column: &column,
                    trust: &ground.trust,
                    snapshot,
                    stored: true,
                }
                .eval(Some(&ground.node));
                if subject {
                    let literal = match value {
                        Val::Null => None,
                        Val::Int(i) => Some(Literal {
                            text: i.to_string(),
                            kind: crate::nonnull::LitKind::Integer,
                        }),
                        Val::Text(t) => Some(Literal {
                            text: t,
                            kind: crate::nonnull::LitKind::String,
                        }),
                        Val::Bool(b) => Some(Literal::boolean(b)),
                        _ => continue 'atoms,
                    };
                    match literal {
                        None => null = true,
                        Some(l) => {
                            non_null = true;
                            if !values.contains(&l) {
                                values.push(l);
                            }
                        }
                    }
                } else {
                    found = found.union(match value {
                        Val::Bool(b) => TruthSet::of_bool(Some(b)),
                        Val::Null => TruthSet::of_bool(None),
                        _ => continue 'atoms,
                    });
                }
                // The next combination.
                let mut i = 0;
                while i < index.len() {
                    index[i] += 1;
                    if index[i] < choices[i].1.len() {
                        break;
                    }
                    index[i] = 0;
                    i += 1;
                }
                if i == index.len() {
                    break;
                }
            }
            if subject {
                // What it is, over every combination: NULL in all of them,
                // never NULL, one of the values.
                if !non_null {
                    changed |= learn(s, &Lit::IsNull(key.clone()));
                } else {
                    if !null {
                        changed |= learn(s, &Lit::NotNull(key.clone()));
                    }
                    changed |= learn(s, &Lit::Val(key.clone(), ValPred::In(values)));
                }
                continue;
            }
            let learned = known.intersect(found);
            if learned != known {
                s.atoms.insert(key.clone(), learned);
                changed = true;
            }
        }
        changed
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
    /// entry `alias` (see [`ClauseSet::derive`]): an expression
    /// subject proven non-NULL, and `x ->> 'k'` of a key `x -> 'k'` proven
    /// non-NULL whose JSON type isn't `null`. Each under the forms a
    /// query writes it in: qualified by the alias, or bare.
    fn expression_facts(&self, alias: &str, k: &Knowledge<'_>, s: &Solved) -> HashSet<String> {
        let keys = |subject: &Subject| {
            [Some(alias), None]
                .map(|q| crate::nonnull::exprs::key(Some(&subject.node(q))))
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

    /// What the constraints prove of a row whose columns are named by joint
    /// clause names (`alias\u{4}column`, see `crate::nonnull::joint_name`):
    /// only column facts, mapped back to `(alias, column)` — never
    /// expression facts or entry-is-there facts. A name that is no
    /// column's (an expression subject, an atom) is left out.
    pub(crate) fn derive_qualified(&self, k: &Knowledge<'_>) -> Facts {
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
        let col = |n: &String| -> Option<Col> {
            crate::nonnull::joint_split(n).map(|(a, c)| (a.to_owned(), c.to_owned()))
        };
        for n in &non_null {
            if let Some(c) = col(n) {
                out.columns.insert(c);
            }
        }
        for n in &s.null {
            if let Some(c) = col(n) {
                out.nulls.insert(c);
            }
        }
        for (n, ps) in &s.preds {
            let Some(c) = col(n) else { continue };
            for p in ps {
                if !out.preds.contains(&(c.clone(), p.clone())) {
                    out.preds.push((c.clone(), p.clone()));
                }
            }
        }
        for d in &s.disjunctions {
            // A set with a name that is no column's says nothing of what the
            // rest are: left out.
            let Some(cols): Option<BTreeSet<Col>> = d.iter().map(col).collect() else {
                continue;
            };
            match cols.len() {
                0 => {}
                1 => {
                    out.columns
                        .insert(cols.into_iter().next().expect("one column"));
                }
                _ => {
                    if !out.disjunctions.contains(&cols) {
                        out.disjunctions.push(cols);
                    }
                }
            }
        }
        out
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
                    let key = crate::nonnull::exprs::key(Some(&subject.node(q)));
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

    /// [`Self::contradicts`], evaluating the opaque atoms it can (see
    /// [`Self::ground_atoms`]).
    pub(in crate::nonnull) fn contradicts_in(
        &self,
        k: &Knowledge<'_>,
        snapshot: &PgCatalog,
    ) -> bool {
        let s = self.solve_in(k, None, Some(snapshot));
        s.contradiction
            || self.splits(k, &s).iter().any(|(c, cands)| {
                cands
                    .iter()
                    .all(|x| self.solve_in(k, Some((c, x)), Some(snapshot)).contradiction)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nonnull::{CmpOp, LitKind};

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
    fn none() -> ClauseSet {
        ClauseSet {
            clauses: Vec::new(),
            expr_clauses: Vec::new(),
            spaces: HashMap::new(),
            subjects: HashMap::new(),
            typeof_of: HashMap::new(),
            derived: DeriveMemo::default(),
            grounds: HashMap::new(),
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

    /// Two entries' constraints writing the same opaque text are about
    /// different rows: merged for a joint solve, they stay apart. Untagged,
    /// one's `x > y` TRUE and the other's FALSE would contradict.
    #[test]
    fn row_atoms_keep_two_entries_apart() {
        let with = |truth: Truth| ClauseSet {
            clauses: vec![Clause {
                arms: vec![vec![atom("x > y", truth)]],
            }],
            ..none()
        };
        let merged = with(Truth::True)
            .with_row_atoms("t")
            .merge(with(Truth::False).with_row_atoms("v"));
        assert!(!merged.contradicts(&unknowing()));
        // The same row's do meet.
        let same = with(Truth::True)
            .with_row_atoms("t")
            .merge(with(Truth::False).with_row_atoms("t"));
        assert!(same.contradicts(&unknowing()));
    }
}
