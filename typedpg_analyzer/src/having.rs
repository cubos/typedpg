//! What a HAVING clause proves of the groups it keeps, and how the builtin
//! aggregates behave over rows lacking values — what decides whether an
//! aggregate's result can be NULL.

use typedpg_pg_query::ast;

use crate::ddl::cooked::Cooker;
use crate::eval::{Fact, Folder};
use crate::expr;
use crate::nonnull::Col;
use crate::pg_catalog::PgCatalog;
use crate::scope::Scope;

/// What a HAVING clause proves of every group (or, without GROUP BY, the
/// single aggregate row) it lets through.
#[derive(Debug, Default)]
pub(crate) struct HavingFacts {
    /// The group has rows: HAVING is FALSE or NULL over an empty input
    /// (`count(*) > 0`, `max(a) > 0`, `NOT (count(*) <= 0)`, …).
    pub input_not_empty: bool,
    /// Columns some row of the group has non-NULL: HAVING is FALSE or
    /// NULL when none has (`count(b) > 0`, `sum(b) > 0`).
    pub nonnull_inputs: Vec<Col>,
}

/// How a builtin aggregate behaves over rows lacking a value, by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AggregateClass {
    /// `count`, `regr_count`: 0 over no (non-NULL) input, never NULL.
    Count,
    /// The hypothetical-set `rank` / `dense_rank` / `percent_rank` /
    /// `cume_dist`: the hypothetical row is always ranked, never NULL.
    Hypothetical,
    /// Non-strict transition functions keeping (or skipping) NULL inputs
    /// but always building a state: NULL only over no rows at all.
    NullKeeping,
    /// The rest: NULL over no rows, and over rows whose aggregated values
    /// are all NULL (`max`, `sum`, `string_agg`'s value, `percentile_cont`'s
    /// ordering value, `xmlagg`, `range_agg`, …).
    Strict,
}

/// The class of the builtin aggregate `name` (see [`AggregateClass`]).
/// Taken from `pg_aggregate` on PostgreSQL 18 (transition function
/// strictness, initial condition, final function) and confirmed there over
/// an empty, an all-NULL and a non-NULL input for each.
pub(crate) fn aggregate_class(name: &str) -> AggregateClass {
    match name {
        "count" | "regr_count" => AggregateClass::Count,
        "rank" | "dense_rank" | "percent_rank" | "cume_dist" => AggregateClass::Hypothetical,
        "array_agg"
        | "json_agg"
        | "json_agg_strict"
        | "jsonb_agg"
        | "jsonb_agg_strict"
        | "json_object_agg"
        | "json_object_agg_strict"
        | "json_object_agg_unique"
        | "json_object_agg_unique_strict"
        | "jsonb_object_agg"
        | "jsonb_object_agg_strict"
        | "jsonb_object_agg_unique"
        | "jsonb_object_agg_unique_strict" => AggregateClass::NullKeeping,
        _ => AggregateClass::Strict,
    }
}

/// The name of the aggregate a plain call (no OVER) refers to, when every
/// routine of that name it can reach is a `pg_catalog` aggregate — so the
/// call is to the builtin whatever its argument types.
pub(crate) fn builtin_aggregate_name<'a>(
    fc: &'a ast::FuncCall,
    snapshot: &PgCatalog,
) -> Option<&'a str> {
    if fc.over.is_some() {
        return None;
    }
    let (schema, name) = match fc.funcname.as_slice() {
        [n] => (None, n),
        [s, n] => (Some(string_of(s.as_ref())?), n),
        _ => return None,
    };
    let name = string_of(name.as_ref())?;
    if schema.is_some_and(|s| s != "pg_catalog") {
        return None;
    }
    let catalog = snapshot.pg_catalog_oid()?;
    let procs = snapshot.find_functions(schema, name);
    (!procs.is_empty()
        && procs.iter().all(|p| {
            p.pronamespace == catalog && p.prokind == crate::pg_catalog::ProKind::Aggregate
        }))
    .then_some(name)
}

/// Whether an aggregate call belongs to the query level of `scope`: PG
/// assigns it to the innermost level of the columns it reads, so one over
/// outer columns only (`count(outer.x)`) is the outer query's — its value
/// says nothing of this level's groups. A call holding a subquery is not
/// looked into.
fn is_current_level(fc_node: Option<&ast::Node>, scope: &Scope) -> bool {
    let own = crate::nonnull::own_aliases(scope);
    let (mut refs, mut current, mut opaque) = (0, false, false);
    crate::resolve::visit_same_level(fc_node, &mut |e| match e {
        Some(ast::Node::ColumnRef(_)) => {
            refs += 1;
            match column_of(e, scope) {
                Some((alias, _)) if own.contains(&alias) => current = true,
                Some(_) => {}
                None => opaque = true,
            }
        }
        Some(ast::Node::SubLink(_)) => opaque = true,
        _ => {}
    });
    !opaque && (refs == 0 || current)
}

fn string_of(n: Option<&ast::Node>) -> Option<&str> {
    match n? {
        ast::Node::String(s) => Some(s.sval.as_str()),
        _ => None,
    }
}

/// The values an aggregate reads (`string_agg`'s delimiter and an
/// ordered-set aggregate's direct arguments aside).
pub(crate) fn aggregated_args<'a>(fc: &'a ast::FuncCall, name: &str) -> Vec<Option<&'a ast::Node>> {
    if fc.agg_within_group {
        return fc
            .agg_order
            .iter()
            .filter_map(|o| match o.as_ref() {
                Some(ast::Node::SortBy(sb)) => sb.node.is_some().then_some(sb.node.as_ref()),
                _ => None,
            })
            .collect();
    }
    if name == "string_agg" {
        return fc.args.first().map(Option::as_ref).into_iter().collect();
    }
    fc.args.iter().map(Option::as_ref).collect()
}

/// The column a plain column reference resolves to.
pub(crate) fn column_of(n: Option<&ast::Node>, scope: &Scope) -> Option<Col> {
    let ast::Node::ColumnRef(cr) = n? else {
        return None;
    };
    let parts = expr::extract_string_fields(&cr.fields);
    let (table, col) = match parts.as_slice() {
        [c] => (None, c.as_str()),
        [t, c] => (Some(t.as_str()), c.as_str()),
        _ => return None,
    };
    scope
        .resolve_column(table, col, None)
        .ok()
        .map(|c| (c.table_alias.clone(), c.name.clone()))
}

/// What HAVING proves: it is evaluated, three-valued, under the
/// hypothesis that the group is empty — every count 0, every other
/// builtin aggregate but the hypothetical-set ones NULL — and, for each
/// column an aggregate in it reads, that no row of the group has the
/// column non-NULL (its counts 0, the strict aggregates over it NULL).
/// A hypothesis under which HAVING can only be FALSE or NULL is refuted
/// for every group it keeps.
pub(crate) fn having_facts(
    having: Option<&ast::Node>,
    scope: &Scope,
    snapshot: &PgCatalog,
) -> HavingFacts {
    let mut candidates: Vec<Col> = Vec::new();
    crate::resolve::visit_same_level(having, &mut |e| {
        if let Some(ast::Node::FuncCall(fc)) = e
            && let Some(name) = builtin_aggregate_name(fc, snapshot)
            && is_current_level(e, scope)
        {
            for a in aggregated_args(fc, name) {
                if let Some(c) = column_of(a, scope)
                    && !candidates.contains(&c)
                {
                    candidates.push(c);
                }
            }
        }
    });
    let mut facts = HavingFacts::default();
    let Some(having) = having else {
        return facts;
    };
    // Evaluated knowing of its aggregates what `h` says of them.
    let folder = Folder::executing(snapshot);
    let rejected = |cooker: &Cooker<'_>, h: &Hypothesis<'_>| {
        let known = |n: &ast::Node| aggregate_under(n, h, scope, snapshot);
        folder.rejects(&cooker.knowing(&known).cook(having))
    };
    Cooker::over_scope(snapshot, scope, having, &|_| None, |cooker| {
        facts.input_not_empty = rejected(cooker, &Hypothesis::Empty);
        for col in candidates {
            if rejected(cooker, &Hypothesis::AllNull(&col)) {
                // A row with a non-NULL value is a row.
                facts.input_not_empty = true;
                facts.nonnull_inputs.push(col);
            }
        }
    });
    facts
}

enum Hypothesis<'a> {
    /// The group has no rows.
    Empty,
    /// No row of the group has this column non-NULL.
    AllNull(&'a Col),
}

/// The value `h` gives the aggregate call `node`, if it does.
fn aggregate_under(
    node: &ast::Node,
    h: &Hypothesis<'_>,
    scope: &Scope,
    snapshot: &PgCatalog,
) -> Option<Fact> {
    let ast::Node::FuncCall(fc) = node else {
        return None;
    };
    let name =
        builtin_aggregate_name(fc, snapshot).filter(|_| is_current_level(Some(node), scope))?;
    let zero = || Fact::Value("0".to_owned());
    match (h, aggregate_class(name)) {
        (_, AggregateClass::Hypothetical) => None,
        (Hypothesis::Empty, AggregateClass::Count) => Some(zero()),
        (Hypothesis::Empty, AggregateClass::NullKeeping | AggregateClass::Strict) => {
            Some(Fact::Null)
        }
        (Hypothesis::AllNull(col), class) => {
            // (`count(*)` reads no column.)
            let reads_col = !fc.agg_star
                && aggregated_args(fc, name)
                    .into_iter()
                    .any(|a| column_of(a, scope).as_ref() == Some(*col));
            match class {
                AggregateClass::Count if reads_col => Some(zero()),
                AggregateClass::Strict if reads_col => Some(Fact::Null),
                _ => None,
            }
        }
    }
}
