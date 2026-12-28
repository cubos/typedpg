//! Expressions evaluated over a row or a scope: transformed once, evaluated
//! knowing one thing or another of what they read.

use std::sync::Arc;

use typedpg_pg_query::ast;

use super::{Facts, Folder, NODE_LIMIT, Outcome, Running, Session};
use crate::ddl::cooked::{Cooked, Cooker, Kind, bool_ty};
use crate::pg_catalog::{PgAttribute, PgCatalog, oid};
use crate::scope::Scope;

/// An expression, transformed.
pub(crate) struct Expression<'a> {
    cooker: &'a Cooker<'a>,
    node: &'a ast::Node,
    interp: &'a PgCatalog,
}

impl Expression<'_> {
    /// What it gives executed, knowing `facts` of what it reads.
    pub(crate) fn given(&self, facts: &Facts<'_>) -> Outcome {
        self.folder().outcome(&self.cooked(facts))
    }

    /// Whether it is certainly the boolean `value`, knowing `facts` of what it
    /// reads.
    pub(crate) fn is(&self, facts: &Facts<'_>, value: bool) -> bool {
        let text = if value { "t" } else { "f" };
        self.given(facts) == Outcome::Value(oid::BOOL, text.to_owned())
    }

    /// Whether it is certainly never TRUE (FALSE, NULL or either), knowing
    /// `facts` of what it reads.
    pub(crate) fn rejects(&self, facts: &Facts<'_>) -> bool {
        self.folder().rejects(&self.cooked(facts))
    }

    /// What the planner folds it to, knowing nothing of what it reads.
    pub(super) fn planned(&self) -> Outcome {
        Folder::planning(self.interp).outcome(&self.cooked(&|_| None))
    }

    fn cooked(&self, facts: &Facts<'_>) -> Cooked {
        self.cooker.knowing(facts).cook(self.node)
    }

    fn folder(&self) -> Folder<'_> {
        Folder::executing(self.interp).in_session(Session::executing(self.interp))
    }
}

/// `f` of `node`, an expression over `scope`. `None` when it can't be told
/// what it is, or it reads what a subquery gives.
pub(crate) fn over_scope<R>(
    node: &ast::Node,
    scope: &Scope,
    interp: &PgCatalog,
    f: impl FnOnce(&Expression<'_>) -> R,
) -> Option<R> {
    let limit = NODE_LIMIT.get();
    let evaluable = node
        .nodes()
        .enumerate()
        .all(|(i, (n, ..))| i < limit && !matches!(n, typedpg_pg_query::NodeRef::SubLink(_)));
    if !evaluable {
        return None;
    }
    let _running = Running::enter()?;
    Cooker::over_scope(interp, scope, node, &|_| None, |cooker| {
        f(&Expression {
            cooker,
            node,
            interp,
        })
    })
}

/// `f` of `node`, a stored expression — a CHECK constraint's, a trigger's
/// WHEN — over a row of the columns `attrs`. Its unqualified names are
/// `pg_catalog`'s, whatever the search path (see
/// [`crate::lookup::catalog_first`]), and nobody's privileges are needed.
pub(crate) fn over_row<R>(
    node: &ast::Node,
    attrs: &[PgAttribute],
    interp: &PgCatalog,
    f: impl FnOnce(&Expression<'_>) -> R,
) -> Option<R> {
    let mut scope = Scope::default();
    scope.add_dml_target(
        interp,
        "",
        crate::qualified_name::QualifiedName::new("", ""),
        attrs,
    );
    crate::privileges::suspended(|| {
        crate::lookup::catalog_first(|| {
            over_scope(node, &scope, interp, |e| {
                f(&Expression {
                    cooker: &e.cooker.stored(),
                    ..*e
                })
            })
        })
    })
}

/// The constant expression a part of an expression that reads something
/// stands for, where known.
pub(crate) type Constants<'a> = dyn Fn(&ast::Node) -> Option<Arc<ast::Node>> + 'a;

/// What the condition `node` is, what it reads replaced by the constants
/// `constants` knows: TRUE, FALSE or neither (`Some(None)`: NULL), as every
/// execution finds it. An operand of an AND, an OR or a NOT that reads
/// something else is a condition nobody knows, and leaves the rest standing.
pub(crate) fn truth(
    node: Option<&ast::Node>,
    interp: &PgCatalog,
    constants: &Constants<'_>,
) -> Option<Option<bool>> {
    let folder = Folder::executing(interp).in_session(Session::executing(interp));
    truth_by(folder, None, node, interp, constants)
}

/// [`truth`] of a condition a routine's body evaluates: the body runs under
/// the settings of whoever calls it, its own `SET` clause and what it sets
/// itself, so none is known.
pub(crate) fn truth_in_routine(
    node: Option<&ast::Node>,
    interp: &PgCatalog,
    constants: &Constants<'_>,
) -> Option<Option<bool>> {
    let folder = Folder::executing(interp).in_session(Session::UNKNOWN);
    truth_by(folder, Some(Session::UNKNOWN), node, interp, constants)
}

/// What the planner folds the condition `node` to (see [`truth`]).
pub(crate) fn folded_truth(
    node: Option<&ast::Node>,
    interp: &PgCatalog,
    constants: &Constants<'_>,
) -> Option<Option<bool>> {
    truth_by(Folder::planning(interp), None, node, interp, constants)
}

fn truth_by(
    folder: Folder<'_>,
    session: Option<Session>,
    node: Option<&ast::Node>,
    interp: &PgCatalog,
    constants: &Constants<'_>,
) -> Option<Option<bool>> {
    if super::running() {
        return None;
    }
    let mut left = NODE_LIMIT.get();
    let cooked = operand(node?, interp, constants, session.as_ref(), &mut left)?;
    match folder.outcome(&cooked) {
        Outcome::Value(_, v) => Some(Some(v == "t")),
        Outcome::Null => Some(None),
        Outcome::Error(_) | Outcome::Unknown => None,
    }
}

/// The condition `node` transformed (see [`truth`]). `None` when it is too
/// long.
fn operand(
    node: &ast::Node,
    interp: &PgCatalog,
    constants: &Constants<'_>,
    session: Option<&Session>,
    left: &mut usize,
) -> Option<Cooked> {
    let kind = match node {
        ast::Node::BoolExpr(b) => {
            let args: Option<Vec<Cooked>> = b
                .args
                .iter()
                .map(|a| {
                    crate::stack::step(|| operand(a.as_ref()?, interp, constants, session, left))
                })
                .collect();
            Kind::Bool(b.boolop as u8, args?)
        }
        _ => {
            *left = left.checked_sub(node.nodes().take(*left + 1).count())?;
            // (What stands for a column or a parameter may take an evaluation
            // of its own.)
            let cooked = super::replaced(node, constants).and_then(|node| {
                let _running = Running::enter()?;
                let scope = Scope::default();
                Cooker::over_scope(interp, &scope, &node, &|_| None, |cooker| match session {
                    Some(session) => cooker.in_session(session.clone()).condition(&node),
                    None => cooker.condition(&node),
                })
            });
            return Some(cooked.unwrap_or(Cooked {
                kind: Kind::Raw(None),
                ty: Some(bool_ty()),
            }));
        }
    };
    Some(Cooked {
        kind,
        ty: Some(bool_ty()),
    })
}
