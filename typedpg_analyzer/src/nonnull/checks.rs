//! A table's CHECK constraints as knowledge about its rows.
//!
//! Every row of a table satisfies its validated CHECK constraints: each
//! one is TRUE or NULL — *not FALSE* — for it. Only constraints PG has
//! checked against every row count (`convalidated` and `conenforced`):
//! rows older than a `NOT VALID` constraint may break it, and a
//! deferrable foreign key may be violated until COMMIT, so neither is
//! evidence about stored rows. So are the constraints PG implies: a
//! partition's bound (`get_qual_from_partbound`: a range key is never
//! NULL, a list key is one of its values) and a validated, non-deferrable
//! `MATCH FULL` foreign key's all-or-nothing NULLs. The reasoning over
//! the clauses they read as lives in [`super::logic`].
//!
//! A comparison (and a `num_nulls` call) is read only when it resolved to
//! the built-in one when the constraint was created — as PG keeps it, by
//! OID (see [`crate::ddl::tables::check_inherit::CheckDef::cook`]): an
//! exact-signature `=` of a user's on an enum or a domain says nothing of
//! the values it compares.
//!
//! [`RelationChecks::check_implied_by`] asks whether the enforced CHECKs of
//! one catalog's relation weakly imply a constraint of another's: the old
//! checks read as clauses, the new conjunct negated and read exactly (the
//! arms in which it is FALSE), and whether any row satisfies all of them.
//! A column whose type or collation changed between the catalogs is not
//! reasoned about.

use std::collections::{HashMap, HashSet};

use typedpg_pg_query::ast;

use crate::oid::{PgClassOid, PgTypeOid};
use crate::pg_catalog::PgCatalog;

pub(crate) use super::logic::{Clause, ClauseSet, Knowledge, Space};
use super::logic::{Cx, DeriveMemo, Lit, cnf, column_name, conjuncts, dnf};
use super::{Literal, StrictNode, Trust, TrustedNodes, ValPred};

/// The CHECK constraints of one relation, as a clause set.
pub(crate) type RelationChecks = ClauseSet;

impl ClauseSet {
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
            return Self::build(snapshot, relid, false);
        }
        let cache = snapshot.relation_checks.clone();
        if let Some(hit) = cache.lock().ok().and_then(|c| c.get(&relid).cloned()) {
            return hit;
        }
        let built = Self::build(snapshot, relid, false);
        if let Ok(mut c) = cache.lock() {
            c.insert(relid, built.clone());
        }
        built
    }

    /// [`Self::of`] for a row an INSERT routes into partitioned table
    /// `relid`: ExecFindPartition finds it a partition whose bound (and
    /// whose ancestors' bounds) its key satisfies, a foreign one too.
    pub(crate) fn of_routed(snapshot: &PgCatalog, relid: PgClassOid) -> Option<RelationChecks> {
        if reads_foreign_rows(snapshot, relid, 0) {
            Self::build(snapshot, relid, true)
        } else {
            Self::of(snapshot, relid)
        }
    }

    /// Only what PostgreSQL has checked of every row there is: `NOT VALID`
    /// CHECK constraints (and a foreign key's all-or-nothing NULLs when it
    /// is `NOT VALID` or deferrable) are left out — rows older than the
    /// constraint may break it, and a deferrable one may be violated until
    /// COMMIT (see [`Self::fixed_value`]).
    fn build(snapshot: &PgCatalog, relid: PgClassOid, routed: bool) -> Option<RelationChecks> {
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
                    && c.convalidated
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
                name_of: None,
                grounds: None,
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
        clauses.extend(partition_clauses(snapshot, relid, routed));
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

    /// Whether column `column` of relation `relid`, when non-NULL, holds the
    /// same value in every row: what the validated CHECK constraints (and
    /// the partition bound) leave it is one value — `CHECK (kind = 'a')`,
    /// `CHECK (flag)`, `CHECK (n BETWEEN 1 AND 1)`, or one CHECK limiting it
    /// and another narrowing it further. Each comparison is read as the
    /// operator it resolved to when the constraint was created, the built-in
    /// one only, so a user's `=` that may hold for different values reads
    /// as nothing. A relation no non-NULL value of the column can be a row
    /// of holds no row: then too. `NOT VALID` constraints are left out: old
    /// rows may break them.
    pub(crate) fn fixed_value(snapshot: &PgCatalog, relid: PgClassOid, column: &str) -> bool {
        let Some(attr) = snapshot
            .attributes_of(relid)
            .iter()
            .find(|a| a.attnum > 0 && a.attname == column)
        else {
            return false;
        };
        let Some(set) = Self::build(snapshot, relid, false) else {
            return false;
        };
        let non_null = |c: &str| c == column;
        let nothing = |_: &str| false;
        let no_value = |_: &str| None;
        let no_preds = |_: &str| Vec::new();
        let k = Knowledge {
            non_null: &non_null,
            null: &nothing,
            equals: &no_value,
            preds: &no_preds,
        };
        let Some(preds) = set.column_preds(column, &k) else {
            return true;
        };
        Space::of(attr.atttypid, attr.attcollation, snapshot)
            .candidates_of(&preds)
            .is_some_and(|values| values.len() == 1)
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

    /// Whether `expr`, as [`Self::surely_false`] reads it, is surely not
    /// FALSE — TRUE or NULL — for the row `k` describes: a CHECK it is a
    /// conjunct of passes the row. Its FALSE reading (`NOT expr` TRUE) is
    /// refuted.
    pub(crate) fn surely_not_false(
        snapshot: &PgCatalog,
        attrs: &[crate::pg_catalog::PgAttribute],
        expr: Option<&ast::Node>,
        trust: &TrustedNodes,
        k: &Knowledge<'_>,
    ) -> bool {
        let negated = ast::Node::BoolExpr(typedpg_pg_query::NodeBox::new(ast::BoolExpr {
            boolop: ast::BoolExprType::NotExpr,
            args: vec![expr.cloned()],
            location: -1,
        }));
        Self::refuted_expr(snapshot, attrs, Some(&negated), trust, k, true)
    }

    /// [`Self::surely_false`] over the columns `attrs` (a domain's `VALUE`).
    pub(crate) fn surely_false_over(
        snapshot: &PgCatalog,
        attrs: &[crate::pg_catalog::PgAttribute],
        expr: Option<&ast::Node>,
        trust: &TrustedNodes,
        k: &Knowledge<'_>,
    ) -> bool {
        Self::refuted_expr(snapshot, attrs, expr, trust, k, false)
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
        let grounds = std::cell::RefCell::new(HashMap::new());
        let cx = Cx {
            is_composite: &is_composite,
            column_type: &column_type,
            name_of: None,
            grounds: Some(&grounds),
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
        // Every clause is solved, those about an expression subject too
        // (`length(name) > 1`): the question is whether any row can be
        // the one `k` describes, not what holds of expressions.
        let checks = Self::assembled(
            snapshot,
            attrs,
            &column_type,
            clauses,
            subjects.into_inner(),
            false,
        )
        .with_grounds(grounds.into_inner());
        // A row no value can be (an enum column given no label of it) is
        // rejected before any constraint is evaluated.
        let nothing = RelationChecks {
            clauses: Vec::new(),
            derived: DeriveMemo::default(),
            ..checks.clone()
        };
        // Its opaque leaves are evaluated where the columns they read hold
        // a few known values (`length(name) > 1` of a written 'a').
        !nothing.contradicts(k) && checks.contradicts_in(k, snapshot)
    }

    /// Whether `new_expr` — a conjunct of an enforced CHECK constraint of
    /// relation `new_relid` of `new_snapshot`, its operators and functions
    /// resolved as `new_trust` says — is weakly implied by the validated
    /// CHECK constraints of relation `old_relid` of `old_snapshot`: every
    /// row for which none of them is FALSE is a row for which it isn't
    /// either. (`NOT VALID` ones prove nothing of stored rows, so they are
    /// left out.) A new constraint on a column may then reject no row the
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
                    && c.convalidated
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
                name_of: None,
                grounds: None,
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
            name_of: None,
            grounds: None,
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
}

/// The top-level conjuncts of the validated CHECK constraints of relation
/// `relid` that bind every row a scan of it returns (a `NO INHERIT` one
/// doesn't when the relation has children, as in [`RelationChecks::of`];
/// a `NOT VALID` one doesn't bind rows stored before it), each with what
/// its constraint resolved to when it was created.
fn binding_conjuncts(
    snapshot: &PgCatalog,
    relid: PgClassOid,
) -> Vec<(Option<&ast::Node>, &TrustedNodes)> {
    static UNTRUSTED: std::sync::LazyLock<TrustedNodes> =
        std::sync::LazyLock::new(TrustedNodes::default);
    let has_children = snapshot.pg_inherits.iter().any(|i| i.inhparent == relid);
    let mut out = Vec::new();
    for con in snapshot.pg_constraint.values().filter(|c| {
        c.conrelid == relid
            && c.contype == crate::pg_catalog::ConType::Check
            && c.conenforced
            && c.convalidated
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
        name_of: None,
        grounds: None,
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
        name_of: None,
        grounds: None,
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
/// every one of its partitions' bounds does. Nothing when `relid` reads a
/// foreign table's rows: PG checks a bound on the rows written through
/// the local table, never on those a foreign server returns (the bound
/// only prunes), so they may hold any key, NULL included — unless the
/// rows are `routed` into `relid` by an INSERT (see
/// [`ClauseSet::of_routed`]).
fn partition_clauses(snapshot: &PgCatalog, relid: PgClassOid, routed: bool) -> Vec<Clause> {
    use crate::ddl::tables::partbound::bound_facts;
    let mut out = Vec::new();
    if !routed && reads_foreign_rows(snapshot, relid, 0) {
        return out;
    }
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

/// Whether scanning `rel` reads a foreign table's rows: it is one, or one
/// of its partitions (recursively) is.
fn reads_foreign_rows(snapshot: &PgCatalog, rel: PgClassOid, depth: u32) -> bool {
    match snapshot.pg_class.get(&rel).map(|c| c.relkind) {
        Some(crate::pg_catalog::RelKind::ForeignTable) => true,
        Some(crate::pg_catalog::RelKind::Partitioned) => {
            depth > 32
                || crate::ddl::tables::inherit::children_of(snapshot, rel)
                    .into_iter()
                    .any(|c| reads_foreign_rows(snapshot, c, depth + 1))
        }
        _ => false,
    }
}

/// A `MATCH FULL` foreign key of `relid` over several columns: its
/// columns are all NULL or none is (`RI_FKey_check` rejects a mix). Only
/// a validated, non-deferrable one proves it of stored rows (a `NOT
/// VALID` one never checked them; a deferrable one may be violated until
/// COMMIT), and not with the relation's RI triggers disabled.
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
                && c.convalidated
                && c.conkey.len() > 1
                && snapshot
                    .fk_details
                    .get(&c.oid)
                    .is_some_and(|d| d.match_full() && !d.deferrable())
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
