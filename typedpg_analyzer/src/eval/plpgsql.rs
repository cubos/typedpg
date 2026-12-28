//! PL/pgSQL's expressions: evaluated over the variables they read, and
//! converted to the type of the one they are assigned to.

use typedpg_pg_query::ast;

use super::condition::over_scope;
use super::{Fact, Outcome, Session, executed, input, output};
use crate::coerce::{CoercionContext, coercion_pathway};
use crate::oid::PgTypeOid;
use crate::pg_catalog::{PgAttribute, PgCatalog, TypType, oid};
use crate::scope::Scope;

/// The `i`th thing an expression given to [`plpgsql`] reads.
pub(crate) fn read(i: usize) -> ast::Node {
    ast::Node::ColumnRef(
        ast::ColumnRef {
            fields: vec![Some(ast::Node::String(
                ast::String {
                    sval: format!("read_{i}"),
                }
                .into(),
            ))],
            location: -1,
        }
        .into(),
    )
}

/// What the PL/pgSQL expression `node`, which reads [`read`]s of the types
/// `types`, gives for each of `values` (`None`: a value that isn't known).
///
/// exec_eval_simple_expr plans a `simple` one once, for any values: an error of
/// a constant part is raised whatever they are (`v > 0 AND 1/0 = 1`).
pub(crate) fn plpgsql(
    node: &ast::Node,
    types: &[(PgTypeOid, Option<i32>)],
    values: &[Vec<Option<Fact>>],
    simple: bool,
    interp: &PgCatalog,
) -> Vec<Outcome> {
    let all = |outcome: Outcome| vec![outcome; values.len()];
    // exec_simple_check_plan: an untyped literal is `text`.
    if let ast::Node::AConst(c) = node {
        match &c.val {
            _ if c.isnull => return all(Outcome::Null),
            Some(ast::AConstValue::String(s)) => {
                return all(Outcome::Value(oid::TEXT, s.sval.clone()));
            }
            _ => {}
        }
    }
    let attrs: Vec<PgAttribute> = (1i16..)
        .zip(types)
        .map(|(attnum, (t, typmod))| PgAttribute {
            attrelid: crate::oid::PgClassOid::from_raw(1),
            attname: format!("read_{}", attnum - 1),
            atttypid: *t,
            attnum,
            attnotnull: false,
            atthasdef: false,
            attgenerated: None,
            atttypmod: *typmod,
            attidentity: None,
            attcollation: interp.get_type(*t).and_then(|t| t.typcollation),
            attislocal: true,
            attinhcount: 0,
        })
        .collect();
    let mut scope = Scope::default();
    scope.add_dml_target(
        interp,
        "",
        crate::qualified_name::QualifiedName::new("", ""),
        &attrs,
    );
    let evaluated = crate::privileges::suspended(|| {
        over_scope(node, &scope, interp, |e| {
            // Only a simple expression is certainly planned for any values:
            // one with a sub-select goes through the plan cache, whose custom
            // plans fold the variables' values first.
            if let error @ Outcome::Error(_) = e.planned() {
                return all(if simple { error } else { Outcome::Unknown });
            }
            values
                .iter()
                .map(|values| {
                    e.given(&|node| {
                        let index = (0..values.len()).find(|i| *node == read(*i))?;
                        values.get(index)?.clone()
                    })
                })
                .collect()
        })
    });
    evaluated.unwrap_or_else(|| all(Outcome::Unknown))
}

/// `value`, of type `source`, as a variable of type `target` and modifier
/// `typmod` takes it (exec_cast_value): by an assignment cast, else through
/// its text.
pub(crate) fn assigned(
    source: PgTypeOid,
    value: Option<&str>,
    target: PgTypeOid,
    typmod: Option<i32>,
    interp: &PgCatalog,
) -> Outcome {
    let is_domain = interp
        .get_type(target)
        .is_none_or(|t| t.typtype == TypType::Domain);
    let Some(value) = value.filter(|_| !is_domain) else {
        return if is_domain {
            Outcome::Unknown
        } else {
            Outcome::Null
        };
    };
    if source == target && typmod.is_none() {
        return Outcome::Value(target, value.to_owned());
    }
    let session = Session::declared(interp);
    let cast = source == target
        || coercion_pathway(target, source, CoercionContext::Assignment, interp).is_some();
    let (t, value) = if cast {
        (source, value.to_owned())
    } else {
        let Some(text) = output(&session, source, value) else {
            return Outcome::Unknown;
        };
        match input(&session, target, None, &text) {
            Outcome::Value(t, value) if typmod.is_some() => (t, value),
            read => return read,
        }
    };
    let node = super::literal(t, Some(&value));
    executed(&node, target, typmod, interp, session)
}

/// The text a `RAISE` or a `format('%s')` shows of `value`, of type `t`.
pub(crate) fn printed(interp: &PgCatalog, t: PgTypeOid, value: &str) -> Option<String> {
    output(&Session::declared(interp), t, value)
}
