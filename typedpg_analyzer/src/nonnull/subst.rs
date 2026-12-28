//! What a qual says about a column it isn't strict in: evaluate it with
//! the column replaced by NULL — every other column unknown.
//! `coalesce(b, 0) > 0` is `0 > 0`, FALSE, for a NULL `b`: so a row it
//! passes has `b` non-NULL, although `coalesce` is not strict. Likewise a
//! WHEN that is TRUE for a NULL `b` (`coalesce(b, 0) = 0`,
//! `num_nulls(b) > 0`) leaves `b` non-NULL in the branches after it. PG
//! itself proves nothing of the sort.
//!
//! (An evaluation that raises an error instead yields no row, which is fine
//! for every caller.)

use std::collections::BTreeSet;

use typedpg_pg_query::ast;

use super::{Col, Facts, plain_column};
use crate::eval::{Expression, Fact, over_scope};
use crate::pg_catalog::PgCatalog;
use crate::scope::Scope;

/// The columns of `node` that, replaced by NULL, make it what `excluded`
/// says it isn't.
pub(super) fn substituted(
    node: Option<&ast::Node>,
    scope: &Scope,
    snapshot: &PgCatalog,
    excluded: impl Fn(&Expression<'_>, &crate::eval::Facts<'_>) -> bool,
) -> Facts {
    let mut out = Facts::default();
    let columns = candidate_columns(node, scope);
    let Some(node) = node.filter(|_| !columns.is_empty()) else {
        return out;
    };
    over_scope(node, scope, snapshot, |e| {
        for col in columns {
            let null = |n: &ast::Node| {
                plain_column(n, scope)
                    .is_some_and(|(c, _)| c == col)
                    .then_some(Fact::Null)
            };
            if excluded(e, &null) {
                out = std::mem::take(&mut out).union(Facts::column(&col.0, &col.1));
            }
        }
    });
    out
}

/// The largest qual (in nodes) and the most columns substituted.
const MAX_NODES: usize = 256;
const MAX_COLUMNS: usize = 16;

/// The plain columns of this level `n` references (not those inside a
/// sublink), if it is small enough to evaluate once per column.
fn candidate_columns(n: Option<&ast::Node>, scope: &Scope) -> Vec<Col> {
    let mut out = BTreeSet::new();
    let mut count = 0usize;
    if !collect(n, scope, &mut out, &mut count) || out.len() > MAX_COLUMNS {
        return Vec::new();
    }
    out.into_iter().collect()
}

fn collect(
    n: Option<&ast::Node>,
    scope: &Scope,
    out: &mut BTreeSet<Col>,
    count: &mut usize,
) -> bool {
    *count += 1;
    if *count > MAX_NODES {
        return false;
    }
    let mut each =
        |ns: &[Option<ast::Node>]| ns.iter().all(|c| collect(c.as_ref(), scope, out, count));
    match n {
        Some(n @ ast::Node::ColumnRef(_)) => {
            if let Some((c, _)) = plain_column(n, scope) {
                out.insert(c);
            }
            true
        }
        Some(ast::Node::AExpr(e)) => {
            let kids: Vec<Option<ast::Node>> = [&e.lexpr, &e.rexpr]
                .into_iter()
                .filter(|b| b.is_some())
                .cloned()
                .collect();
            each(&kids)
        }
        Some(ast::Node::BoolExpr(b)) => each(&b.args),
        Some(ast::Node::FuncCall(f)) => each(&f.args),
        Some(ast::Node::List(l)) => each(&l.items),
        Some(ast::Node::CoalesceExpr(c)) => each(&c.args),
        Some(ast::Node::CaseExpr(c)) => {
            let mut kids: Vec<Option<ast::Node>> = vec![c.arg.clone(), c.defresult.clone()];
            for w in c.args.iter().flatten() {
                if let ast::Node::CaseWhen(w) = w {
                    kids.push(w.expr.clone());
                    kids.push(w.result.clone());
                }
            }
            each(&kids)
        }
        Some(ast::Node::MinMaxExpr(m)) => each(&m.args),
        Some(ast::Node::RowExpr(r)) => each(&r.args),
        Some(ast::Node::TypeCast(c)) => c
            .arg
            .as_ref()
            .is_none_or(|a| collect(Some(a), scope, out, count)),
        Some(ast::Node::CollateClause(c)) => c
            .arg
            .as_ref()
            .is_none_or(|a| collect(Some(a), scope, out, count)),
        Some(ast::Node::NamedArgExpr(a)) => a
            .arg
            .as_ref()
            .is_none_or(|a| collect(Some(a), scope, out, count)),
        Some(ast::Node::NullTest(t)) => t
            .arg
            .as_ref()
            .is_none_or(|a| collect(Some(a), scope, out, count)),
        Some(ast::Node::BooleanTest(t)) => t
            .arg
            .as_ref()
            .is_none_or(|a| collect(Some(a), scope, out, count)),
        _ => true,
    }
}
