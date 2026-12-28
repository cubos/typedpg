use super::*;
use crate::ddl::depend::ObjectAddress;
use typedpg_pg_query::NodeBox;
use typedpg_pg_query::ast;

/// The integer type behind a `smallserial` / `serial` / `bigserial` column
/// type, or `None` for any other type name. Mirrors the check at the top of
/// `transformColumnDefinition` (`parse_utilcmd.c`): the name must be
/// unqualified or `pg_catalog`-qualified, with no array bounds.
pub(crate) fn serial_base_type(tn: &typedpg_pg_query::ast::TypeName) -> Option<PgTypeOid> {
    use crate::pg_catalog::oid;
    if !tn.array_bounds.is_empty() || tn.pct_type {
        return None;
    }
    let parts: Vec<&str> = tn
        .names
        .iter()
        .filter_map(|n| super::super::util::node_string(n.as_ref()))
        .collect();
    let name = match parts.as_slice() {
        [name] | ["pg_catalog", name] => *name,
        _ => return None,
    };
    match name {
        "smallserial" | "serial2" => Some(oid::INT2),
        "serial" | "serial4" => Some(oid::INT4),
        "bigserial" | "serial8" => Some(oid::INT8),
        _ => None,
    }
}

/// find_composite_type_dependencies (tablecmds.c, as PostgreSQL 18.7 has
/// it): the relation `orig`'s row type (or an attribute type of composite
/// type `orig`) can't change while something holds values of it, or of a
/// type containing it (an array, domain, range or multirange over it, a
/// view's or composite type's row type) — a stored column, or an
/// expression kept in the catalogs: a function's parameter default or
/// inline body, a domain's default, a constraint, a column default, an
/// index's or partition key's expression, a view's query, a trigger, a
/// policy, extended statistics. A function or operator merely taking or
/// returning it doesn't.
pub(crate) fn find_composite_type_dependencies(
    interp: &PgCatalog,
    type_oid: PgTypeOid,
    orig: PgClassOid,
) -> Result<(), DdlError> {
    let mut visited = Vec::new();
    composite_dependencies_of(interp, type_oid, orig, &mut visited)?;
    missing_composite_dependencies(interp, &visited, orig)
}

/// report_type_used_in_column.
fn type_used_in_column(
    interp: &PgCatalog,
    orig: PgClassOid,
    relname: &str,
    attname: &str,
) -> DdlError {
    let orig_name = relname_of(interp, orig);
    let user = format!("{relname}.{attname}");
    DdlError::UnsupportedDdl(match interp.pg_class.get(&orig).map(|c| c.relkind) {
        Some(RelKind::CompositeType) => {
            format!("cannot alter type \"{orig_name}\" because column \"{user}\" uses it")
        }
        Some(RelKind::ForeignTable) => format!(
            "cannot alter foreign table \"{orig_name}\" because column \"{user}\" uses its row \
             type"
        ),
        _ => format!(
            "cannot alter table \"{orig_name}\" because column \"{user}\" uses its row type"
        ),
    })
}

/// report_type_used_in_expr: `object` is getObjectDescription's.
fn type_used_in_expr(interp: &PgCatalog, orig: PgClassOid, object: &str) -> DdlError {
    let orig_name = relname_of(interp, orig);
    DdlError::UnsupportedDdl(match interp.pg_class.get(&orig).map(|c| c.relkind) {
        Some(RelKind::CompositeType) => {
            format!("cannot alter type \"{orig_name}\" because {object} uses it")
        }
        Some(RelKind::ForeignTable) => {
            format!("cannot alter foreign table \"{orig_name}\" because {object} uses its row type")
        }
        _ => format!("cannot alter table \"{orig_name}\" because {object} uses its row type"),
    })
}

/// What `addr`'s stored expressions say about types.
fn expr_type_use(interp: &PgCatalog, addr: ObjectAddress) -> crate::ddl::depend::ExprTypeUse {
    interp
        .expr_type_uses
        .get(&addr)
        .cloned()
        .unwrap_or_default()
}

/// A relation's columns as `(name, type)`: an index's named as
/// FigureIndexColname does, typed by its table's column or its expression.
fn relation_columns(interp: &PgCatalog, relid: PgClassOid) -> Vec<(String, PgTypeOid)> {
    if let Some(index) = interp.pg_index.get(&relid) {
        let names = crate::ddl::indexes::index_attnames(interp, relid);
        let mut results = expr_type_use(interp, ObjectAddress::relation(relid))
            .results
            .into_iter();
        return index
            .indkey
            .iter()
            .zip(names)
            .filter_map(|(&key, name)| {
                let t = if key == 0 {
                    results.next()?
                } else {
                    interp
                        .attributes_of(index.indrelid)
                        .iter()
                        .find(|a| a.attnum == key)?
                        .atttypid
                };
                Some((name, t))
            })
            .collect();
    }
    interp
        .attributes_of(relid)
        .iter()
        .map(|a| (a.attname.clone(), a.atttypid))
        .collect()
}

fn composite_dependencies_of(
    interp: &PgCatalog,
    type_oid: PgTypeOid,
    orig: PgClassOid,
    visited: &mut Vec<PgTypeOid>,
) -> Result<(), DdlError> {
    use crate::ddl::depend;
    use crate::pg_catalog::{PG_CLASS_RELID, PG_PROC_RELID, PG_TYPE_RELID};
    if visited.contains(&type_oid) {
        return Ok(());
    }
    visited.push(type_oid);
    // What depends on the type, as pg_depend's index on the referenced
    // object lists it (in creation order): the types containing it, the
    // columns of it, and what else refers to it.
    let mut dependers: Vec<ObjectAddress> = interp
        .pg_type
        .values()
        .filter(|t| {
            (t.typcategory == TypCategory::Array && t.typelem == Some(type_oid))
                || t.typbasetype == Some(type_oid)
        })
        .map(|t| ObjectAddress::type_(t.oid))
        .chain(
            interp
                .pg_range
                .values()
                .filter(|r| r.rngsubtype == type_oid)
                .map(|r| ObjectAddress::type_(r.rngtypid)),
        )
        .chain(
            interp
                .pg_range
                .get(&type_oid)
                .and_then(|r| r.rngmultitypid)
                .map(ObjectAddress::type_),
        )
        .collect();
    for (rel, attrs) in interp.pg_attribute.iter() {
        for a in attrs.iter().filter(|a| a.atttypid == type_oid) {
            dependers.push(ObjectAddress::column(*rel, a.attnum));
        }
    }
    let target = ObjectAddress::type_(type_oid);
    dependers.extend(
        interp
            .pg_depend
            .iter()
            .filter(|d| {
                d.refclassid == target.classid
                    && d.refobjid == target.objid
                    && !matches!(
                        d.deptype,
                        crate::pg_catalog::DepType::Extension | crate::pg_catalog::DepType::Pin
                    )
            })
            .map(|d| ObjectAddress {
                classid: d.classid,
                objid: d.objid,
                objsubid: d.objsubid,
            })
            .filter(|a| depend::exists(interp, *a)),
    );
    dependers.sort_by_key(|a| (a.objid, a.objsubid));
    dependers.dedup();
    for dep in dependers {
        let classid = dep.classid;
        if classid == crate::pg_catalog::PG_OPERATOR_RELID
            || classid == crate::pg_catalog::PG_CAST_RELID
        {
            // An operator or a cast: what it runs is checked on its own.
            continue;
        }
        if classid == PG_PROC_RELID {
            // Taking or returning the type is fine; a parameter default or
            // an inline body using it isn't.
            if expr_type_use(interp, dep).refers.contains(&type_oid) {
                return Err(type_used_in_expr(
                    interp,
                    orig,
                    &depend::describe(interp, dep),
                ));
            }
            continue;
        }
        if classid == PG_TYPE_RELID {
            // A container: its own uses count, and a domain's default.
            let Some(container) = PgTypeOid::new(dep.objid.get()) else {
                continue;
            };
            composite_dependencies_of(interp, container, orig, visited)?;
            if expr_type_use(interp, dep).refers.contains(&type_oid) {
                return Err(type_used_in_expr(
                    interp,
                    orig,
                    &depend::describe(interp, dep),
                ));
            }
            continue;
        }
        if classid != PG_CLASS_RELID {
            // A constraint, a trigger, a policy, a rule, ...: its
            // expression refers to the type.
            return Err(type_used_in_expr(
                interp,
                orig,
                &depend::describe(interp, dep),
            ));
        }
        let Some(relid) = PgClassOid::new(dep.objid.get()) else {
            continue;
        };
        let Some(class) = interp.pg_class.get(&relid) else {
            continue;
        };
        let columns = relation_columns(interp, relid);
        if dep.objsubid > 0 {
            let Some(attr) = interp
                .attributes_of(relid)
                .iter()
                .find(|a| a.attnum == dep.objsubid)
            else {
                continue;
            };
            if attr.atttypid != type_oid {
                // The column's default or generation expression.
                return Err(type_used_in_expr(
                    interp,
                    orig,
                    &format!(
                        "default value for column {} of {}",
                        attr.attname,
                        depend::describe(interp, ObjectAddress::relation(relid))
                    ),
                ));
            }
        } else if matches!(class.relkind, RelKind::View | RelKind::MaterializedView) {
            // What the view's query refers to: its rule's.
            let kind = if class.relkind == RelKind::View {
                "view"
            } else {
                "materialized view"
            };
            return Err(type_used_in_expr(
                interp,
                orig,
                &format!("rule _RETURN on {kind} {}", class.relname),
            ));
        }
        // A column of the type (a whole-row dependency counts as one when
        // the relation has a column of it).
        let attr = if dep.objsubid > 0 {
            interp
                .attributes_of(relid)
                .iter()
                .find(|a| a.attnum == dep.objsubid)
                .map(|a| a.attname.clone())
        } else {
            columns
                .iter()
                .find(|(_, t)| *t == type_oid)
                .map(|(n, _)| n.clone())
        };
        if let Some(attname) = attr {
            if matches!(
                class.relkind,
                RelKind::Table
                    | RelKind::MaterializedView
                    | RelKind::Index
                    | RelKind::Sequence
                    | RelKind::Partitioned
                    | RelKind::PartitionedIndex
                    | RelKind::ForeignTable
            ) {
                return Err(type_used_in_column(interp, orig, &class.relname, &attname));
            }
            if let Some(row_type) = class.reltype
                && row_type != type_oid
            {
                composite_dependencies_of(interp, row_type, orig, visited)?;
            }
        }
        if dep.objsubid == 0 {
            let uses = expr_type_use(interp, ObjectAddress::relation(relid));
            // A partition key producing the type or using it; an index's
            // expressions or predicate using it.
            if (class.relkind == RelKind::Partitioned
                && (uses.results.contains(&type_oid) || uses.refers.contains(&type_oid)))
                || (matches!(class.relkind, RelKind::Index | RelKind::PartitionedIndex)
                    && uses.refers.contains(&type_oid))
            {
                return Err(type_used_in_expr(
                    interp,
                    orig,
                    &depend::describe(interp, ObjectAddress::relation(relid)),
                ));
            }
        }
    }
    Ok(())
}

/// find_missing_composite_type_dependencies: a partition key, an index
/// expression or a statistics expression producing one of `types` (the
/// type and those containing it) stores values of it.
fn missing_composite_dependencies(
    interp: &PgCatalog,
    types: &[PgTypeOid],
    orig: PgClassOid,
) -> Result<(), DdlError> {
    use crate::ddl::depend::{self, PG_STATISTIC_EXT_RELID};
    let produces = |addr: ObjectAddress| {
        expr_type_use(interp, addr)
            .results
            .iter()
            .any(|t| types.contains(t))
    };
    let mut partitioned: Vec<PgClassOid> = interp
        .partition_specs
        .keys()
        .copied()
        .filter(|r| produces(ObjectAddress::relation(*r)))
        .collect();
    partitioned.sort();
    if let Some(relid) = partitioned.first() {
        return Err(type_used_in_expr(
            interp,
            orig,
            &depend::describe(interp, ObjectAddress::relation(*relid)),
        ));
    }
    let mut indexes: Vec<PgClassOid> = interp
        .pg_index
        .keys()
        .copied()
        .filter(|r| produces(ObjectAddress::relation(*r)))
        .collect();
    indexes.sort();
    if let Some(index) = indexes.first() {
        return Err(type_used_in_expr(
            interp,
            orig,
            &depend::describe(interp, ObjectAddress::relation(*index)),
        ));
    }
    for stats in interp.statistics.iter() {
        let addr = ObjectAddress {
            classid: PG_STATISTIC_EXT_RELID,
            objid: stats.oid,
            objsubid: 0,
        };
        if produces(addr) {
            return Err(type_used_in_expr(
                interp,
                orig,
                &depend::describe(interp, addr),
            ));
        }
    }
    Ok(())
}

/// contain_volatile_functions_after_planning over `expr` analyzed over
/// `relid`'s row: a function it runs — called, through an operator or a
/// cast — is VOLATILE. expression_planner first inlines a simple SQL
/// function (inline_function, which takes a VOLATILE one too): its body's
/// calls count instead of its declaration.
///
/// Not modelled: the planner's folding of a branch that is never taken
/// (`CASE WHEN true THEN 1 ELSE random() END`), whose volatile call is
/// gone after planning; such a default is taken as volatile.
fn expression_is_volatile(
    interp: &PgCatalog,
    relid: PgClassOid,
    expr: Option<&typedpg_pg_query::ast::Node>,
) -> bool {
    let used = std::cell::RefCell::new(Vec::new());
    let _ = crate::ddl::volatile::infer_over_relation(interp, relid, expr, Some(&used));
    used.into_inner().into_iter().any(|oid| {
        let Some(proc) = interp.pg_proc.get(&oid) else {
            return false;
        };
        if proc.provolatile != crate::pg_catalog::ProVolatile::Volatile {
            return false;
        }
        match interp.inline_sql_bodies.get(&oid) {
            Some(body) => crate::expr::plan_fold::may_be_volatile(body.as_ref(), interp),
            None => true,
        }
    })
}

/// ATColumnChangeRequiresRewrite (tablecmds.c) over the planned
/// conversion: ALTER COLUMN TYPE rewrites the rows unless, once
/// expression_planner folded it, the new value is the old column under
/// RelabelTypes (a binary-coercible cast, a COLLATE, a length coercion the
/// type's support function finds a no-op), CoerceToDomains of domains
/// without constraints, and timestamp <-> timestamptz conversions in a
/// session whose TimeZone is UTC. `using` is the USING expression, if any.
/// A virtual generated column has no storage; a stored one follows the
/// same rule.
pub(crate) fn alter_type_rewrites(
    interp: &PgCatalog,
    attr: &PgAttribute,
    new_type: PgTypeOid,
    new_typmod: Option<i32>,
    using: Option<&typedpg_pg_query::ast::Node>,
) -> bool {
    if attr.attgenerated == Some(AttGenerated::Virtual) {
        return false;
    }
    let source = match using {
        None => Some((attr.atttypid, attr.atttypmod.unwrap_or(-1))),
        Some(using) => using_source(interp, attr, using),
    };
    let Some((src, src_typmod)) = source else {
        return true;
    };
    coercion_rewrites(interp, src, src_typmod, new_type, new_typmod.unwrap_or(-1))
}

/// A USING expression that is the column under casts and COLLATE clauses
/// none of which computes a new value: the type and typmod it ends with.
/// `None` for anything else.
fn using_source(
    interp: &PgCatalog,
    attr: &PgAttribute,
    using: &typedpg_pg_query::ast::Node,
) -> Option<(PgTypeOid, i32)> {
    match using {
        ast::Node::ColumnRef(cr)
            if cr
                .fields
                .last()
                .and_then(|n| crate::ddl::util::node_string(n.as_ref()))
                == Some(attr.attname.as_str()) =>
        {
            Some((attr.atttypid, attr.atttypmod.unwrap_or(-1)))
        }
        // eval_const_expressions turns a CollateExpr into a RelabelType.
        ast::Node::CollateClause(c) => using_source(interp, attr, c.arg.as_ref()?),
        ast::Node::TypeCast(tc) => {
            let (from, from_typmod) = using_source(interp, attr, tc.arg.as_ref()?)?;
            let tn = tc.type_name.as_ref()?;
            let to = crate::ddl::util::resolve_type_name(tn, interp)?;
            let to_typmod = crate::typmod::encode(interp, to, tn)
                .ok()
                .flatten()
                .unwrap_or(-1);
            if coercion_rewrites(interp, from, from_typmod, to, to_typmod) {
                return None;
            }
            // A cast to the same type without a typmod changes nothing.
            let typmod = if to_typmod >= 0 {
                to_typmod
            } else if to == from {
                from_typmod
            } else {
                -1
            };
            Some((to, typmod))
        }
        _ => None,
    }
}

/// Whether coercing a value of `(src, src_typmod)` to `(dst, dst_typmod)`
/// computes a new value (see [`alter_type_rewrites`]).
fn coercion_rewrites(
    interp: &PgCatalog,
    src: PgTypeOid,
    src_typmod: i32,
    dst: PgTypeOid,
    dst_typmod: i32,
) -> bool {
    use crate::pg_catalog::oid;
    // coerce_to_domain: the base type's typmod is enforced (a length
    // coercion to it), then the domain's constraints are checked.
    if interp
        .pg_type
        .get(&dst)
        .is_some_and(|t| t.typtype == TypType::Domain)
    {
        if domain_has_constraints(interp, dst) {
            return true;
        }
        let (base, base_typmod) = base_type_and_typmod(interp, dst);
        return coercion_rewrites(interp, src, src_typmod, base, base_typmod);
    }
    // A domain's value is its base type's (its typmod the column's).
    let src = interp.unwrap_domain(src);
    if src != dst {
        let timestamps = [oid::TIMESTAMP, oid::TIMESTAMPTZ];
        let relabel = if timestamps.contains(&src) && timestamps.contains(&dst) {
            // TimestampTimestampTzRequiresRewrite.
            interp.timezone_utc.get()
        } else {
            matches!(
                crate::coerce::coercion_pathway(
                    dst,
                    src,
                    crate::coerce::CoercionContext::Explicit,
                    interp
                ),
                Some(crate::coerce::CoercionPath::Relabel)
            )
        };
        // Then a length coercion of a value whose typmod it doesn't know.
        return !relabel || typmod_coercion_rewrites(dst, -1, dst_typmod);
    }
    typmod_coercion_rewrites(dst, src_typmod, dst_typmod)
}

/// Whether the length coercion of a `typ` value of `src_typmod` to
/// `dst_typmod` computes a new value: none is applied for no typmod, and
/// the type's support function (varchar_support, numeric_support,
/// TemporalSimplify, interval_support, varbit_support) finds some no-ops.
fn typmod_coercion_rewrites(typ: PgTypeOid, src_typmod: i32, dst_typmod: i32) -> bool {
    use crate::pg_catalog::oid;
    const VARBIT: PgTypeOid = PgTypeOid::from_raw(1562);
    use crate::pg_catalog::oid::INTERVAL;
    if dst_typmod < 0 || dst_typmod == src_typmod {
        return false;
    }
    match typ {
        // A wider limit.
        oid::VARCHAR | VARBIT => src_typmod < 0 || dst_typmod < src_typmod,
        // The same scale, a precision no smaller.
        oid::NUMERIC => {
            if src_typmod < 0 {
                return true;
            }
            let (sp, ss) = (((src_typmod - 4) >> 16) & 0xffff, (src_typmod - 4) & 0x7ff);
            let (dp, ds) = (((dst_typmod - 4) >> 16) & 0xffff, (dst_typmod - 4) & 0x7ff);
            !(ss == ds && dp >= sp)
        }
        // The maximum precision, or one no smaller.
        oid::TIMESTAMP | oid::TIMESTAMPTZ | oid::TIME | oid::TIMETZ => {
            !(dst_typmod == 6 || (src_typmod >= 0 && dst_typmod >= src_typmod))
        }
        // The fields' smallest unit and the precision.
        INTERVAL => {
            const FULL_RANGE: i32 = 0x7fff;
            const FULL_PRECISION: i32 = 0xffff;
            const SECOND: i32 = 12;
            let (old_range, old_precis) = if src_typmod < 0 {
                (FULL_RANGE, FULL_PRECISION)
            } else {
                ((src_typmod >> 16) & 0x7fff, src_typmod & 0xffff)
            };
            let (new_range, new_precis) = ((dst_typmod >> 16) & 0x7fff, dst_typmod & 0xffff);
            let fls = |r: i32| 31 - r.leading_zeros() as i32;
            let (new_fls, old_fls) = (fls(new_range), fls(old_range));
            !((new_fls >= SECOND || new_fls >= old_fls)
                && (old_fls < SECOND || new_precis >= 6 || new_precis >= old_precis))
        }
        _ => true,
    }
}

/// getBaseTypeAndTypmod: the type under a domain's chain, with the typmod
/// the domain over it gives it.
fn base_type_and_typmod(interp: &PgCatalog, typ: PgTypeOid) -> (PgTypeOid, i32) {
    let mut current = typ;
    let mut typmod = -1;
    while let Some(t) = interp.pg_type.get(&current) {
        if t.typtype != TypType::Domain {
            break;
        }
        let Some(base) = t.typbasetype else {
            break;
        };
        typmod = t.typtypmod.unwrap_or(-1);
        current = base;
    }
    (current, typmod)
}

/// DomainHasConstraints: a domain in `typ`'s chain carries a CHECK or NOT
/// NULL constraint.
pub(crate) fn domain_has_constraints(interp: &PgCatalog, typ: PgTypeOid) -> bool {
    let mut current = typ;
    while let Some(t) = interp.pg_type.get(&current) {
        if t.typtype != TypType::Domain {
            return false;
        }
        if t.typnotnull
            || interp
                .domain_constraints
                .get(&current)
                .is_some_and(|c| !c.is_empty())
        {
            return true;
        }
        match t.typbasetype {
            Some(base) => current = base,
            None => return false,
        }
    }
    false
}

/// has_partition_attrs: whether the table's partition key reads column
/// `attnum` (as a key column or in a key expression).
fn in_partition_key(interp: &PgCatalog, relid: PgClassOid, attnum: i16) -> bool {
    interp
        .partition_key_attrs
        .get(&relid)
        .is_some_and(|attrs| attrs.contains(&attnum))
}

/// The DEFAULT expression written on a column definition, if any.
pub(crate) fn column_default_expr(
    cd: &typedpg_pg_query::ast::ColumnDef,
) -> Option<Option<&typedpg_pg_query::ast::Node>> {
    cd.raw_default
        .is_some()
        .then_some(cd.raw_default.as_ref())
        .or_else(|| {
            cd.constraints.iter().find_map(|n| match n.as_ref()? {
                ast::Node::Constraint(c) if c.contype == ConstrType::ConstrDefault => {
                    c.raw_expr.is_some().then_some(c.raw_expr.as_ref())
                }
                _ => None,
            })
        })
}

/// Where a column definition is being transformed
/// (`CreateStmtContext`): a typed table (`OF type`), a partition, a
/// partitioned table.
#[derive(Clone, Copy, Default)]
pub(crate) struct ColumnContext {
    pub(crate) of_type: bool,
    pub(crate) partbound: bool,
    pub(crate) partitioned: bool,
}

/// Parse a `ColumnDef` AST node into a `ParsedColumn` (shared between
/// CREATE TABLE and ALTER TABLE ADD COLUMN paths). Ports
/// `transformColumnDefinition` (parse_utilcmd.c): the column's constraint
/// clauses are processed in order, and each conflicting combination is
/// reported where PG reports it.
pub(crate) fn parse_column_def(
    interp: &PgCatalog,
    relname: &str,
    cd: &typedpg_pg_query::ast::ColumnDef,
    pk_columns: &[String],
    cx: ColumnContext,
) -> Result<ParsedColumn, DdlError> {
    use crate::pg_catalog::oid;
    // Detect SERIAL/BIGSERIAL/SMALLSERIAL from type name — typedpg_pg_query keeps the
    // original name and does NOT rewrite to int4 + nextval(...).
    let serial_type = cd.type_name.as_deref().and_then(serial_base_type);
    let is_serial = serial_type.is_some();
    if let Some(tn) = cd.type_name.as_deref()
        && !tn.array_bounds.is_empty()
        && serial_base_type(&typedpg_pg_query::ast::TypeName {
            array_bounds: Vec::new(),
            ..tn.clone()
        })
        .is_some()
    {
        return Err(DdlError::UnsupportedDdl(
            "array of serial is not implemented".into(),
        ));
    }

    let type_oid = match (serial_type, cd.type_name.as_ref()) {
        (Some(oid), _) => oid,
        (None, Some(tn)) => crate::ddl::functions::typename_type_id(interp, tn)?,
        (None, None) => oid::UNKNOWN,
    };

    // Encode any `(n)` / `(p,s)` modifier sitting next to the type name.
    // Empty `typmods` (`varchar` plain) yields `None`.
    let typmod = match cd.type_name.as_ref() {
        Some(tn) => crate::typmod::encode(interp, type_oid, tn)?,
        None => None,
    };

    // transformConstraintAttrs, then the constraints; a serial column gets
    // a trailing `DEFAULT nextval(...)` so a conflicting DEFAULT /
    // GENERATED clause is detected.
    let mut constraints = fold_constraint_attrs(&cd.constraints)?;
    let mut need_notnull = false;
    let mut disallow_noinherit_notnull = false;
    if is_serial {
        constraints.push(typedpg_pg_query::ast::Constraint {
            contype: ConstrType::ConstrDefault,
            ..Default::default()
        });
        need_notnull = true;
        disallow_noinherit_notnull = true;
    }
    if constraints.iter().any(|c| {
        matches!(
            c.contype,
            ConstrType::ConstrIdentity | ConstrType::ConstrPrimary
        )
    }) {
        disallow_noinherit_notnull = true;
    }

    let colname = &cd.colname;
    let conflicting_null = || {
        DdlError::Parse(format!(
            "conflicting NULL/NOT NULL declarations for column \"{colname}\" of table \"{relname}\""
        ))
    };
    let conflicting_no_inherit = || {
        DdlError::Parse(format!(
            "conflicting NO INHERIT declarations for not-null constraints on column \"{colname}\""
        ))
    };
    let both = |what: &str| {
        DdlError::Parse(format!(
            "both {what} specified for column \"{colname}\" of table \"{relname}\""
        ))
    };

    let mut is_not_null = false;
    let mut saw_nullable = false;
    let mut saw_default = false;
    let mut saw_identity = false;
    let mut saw_generated = false;
    // The column's not-null constraint: (name, NO INHERIT).
    let mut notnull: Option<(Option<String>, bool)> = None;
    let mut identity: Option<AttIdentity> = None;
    let mut generated: Option<AttGenerated> = None;
    let mut identity_options = Vec::new();
    for c in &constraints {
        match c.contype {
            ConstrType::ConstrNull => {
                if (saw_nullable && is_not_null) || need_notnull {
                    return Err(conflicting_null());
                }
                is_not_null = false;
                saw_nullable = true;
            }
            ConstrType::ConstrNotnull => {
                if cx.partitioned && c.is_no_inherit {
                    return Err(DdlError::UnsupportedDdl(
                        "not-null constraints on partitioned tables cannot be NO INHERIT".into(),
                    ));
                }
                if saw_nullable && !is_not_null {
                    return Err(conflicting_null());
                }
                if disallow_noinherit_notnull && c.is_no_inherit {
                    return Err(conflicting_no_inherit());
                }
                let name = (!c.conname.is_empty()).then(|| c.conname.clone());
                match notnull.as_mut() {
                    None => {
                        is_not_null = true;
                        saw_nullable = true;
                        need_notnull = false;
                        notnull = Some((name, c.is_no_inherit));
                    }
                    Some((existing, no_inherit)) => {
                        if let (Some(a), Some(b)) = (existing.as_ref(), name.as_ref())
                            && a != b
                        {
                            return Err(DdlError::Parse(format!(
                                "conflicting not-null constraint names \"{a}\" and \"{b}\""
                            )));
                        }
                        if *no_inherit != c.is_no_inherit {
                            return Err(conflicting_no_inherit());
                        }
                        if existing.is_none() {
                            *existing = name;
                        }
                    }
                }
            }
            ConstrType::ConstrDefault => {
                if saw_default {
                    return Err(DdlError::Parse(format!(
                        "multiple default values specified for column \"{colname}\" of table \"{relname}\""
                    )));
                }
                saw_default = true;
            }
            ConstrType::ConstrIdentity => {
                if cx.of_type {
                    return Err(DdlError::UnsupportedDdl(
                        "identity columns are not supported on typed tables".into(),
                    ));
                }
                if cx.partbound {
                    return Err(DdlError::UnsupportedDdl(
                        "identity columns are not supported on partitions".into(),
                    ));
                }
                if saw_identity {
                    return Err(DdlError::Parse(format!(
                        "multiple identity specifications for column \"{colname}\" of table \"{relname}\""
                    )));
                }
                // generateSerialExtraStmts → init_params: the sequence's type.
                if !matches!(type_oid, oid::INT2 | oid::INT4 | oid::INT8) {
                    return Err(DdlError::Parse(
                        "identity column type must be smallint, integer, or bigint".into(),
                    ));
                }
                identity_options.clone_from(&c.options);
                // PG `ATTRIBUTE_IDENTITY_ALWAYS` is `'a'`,
                // `ATTRIBUTE_IDENTITY_BY_DEFAULT` is `'d'`.
                identity = Some(match c.generated_when.as_str() {
                    "a" => AttIdentity::Always,
                    _ => AttIdentity::ByDefault,
                });
                saw_identity = true;
                if !saw_nullable {
                    need_notnull = true;
                } else if !is_not_null {
                    return Err(conflicting_null());
                }
            }
            ConstrType::ConstrGenerated => {
                if cx.of_type {
                    return Err(DdlError::UnsupportedDdl(
                        "generated columns are not supported on typed tables".into(),
                    ));
                }
                if saw_generated {
                    return Err(DdlError::Parse(format!(
                        "multiple generation clauses specified for column \"{colname}\" of table \"{relname}\""
                    )));
                }
                // gram.y's opt_virtual_or_stored: VIRTUAL unless STORED.
                generated = Some(if c.generated_kind == "s" {
                    AttGenerated::Stored
                } else {
                    AttGenerated::Virtual
                });
                if c.raw_expr.is_some() {
                    crate::ddl::volatile::check_no_volatile(
                        c.raw_expr.as_ref(),
                        crate::ddl::volatile::ExprLocation::Generated,
                        interp,
                    )?;
                }
                saw_generated = true;
            }
            ConstrType::ConstrPrimary => {
                if saw_nullable && !is_not_null {
                    return Err(conflicting_null());
                }
                need_notnull = true;
            }
            // CHECK, UNIQUE and FOREIGN KEY are processed with the table's
            // constraints.
            _ => {}
        }
        if saw_default && saw_identity {
            return Err(both("default and identity"));
        }
        if saw_default && saw_generated {
            return Err(both("default and generation expression"));
        }
        if saw_identity && saw_generated {
            return Err(both("identity and generation expression"));
        }
    }
    // A not-null constraint for PRIMARY KEY, SERIAL or IDENTITY.
    if need_notnull && !(saw_nullable && is_not_null) {
        is_not_null = true;
        notnull = Some((None, false));
    }

    let mut not_null = is_not_null;
    if pk_columns.iter().any(|pk| pk == colname) {
        not_null = true;
    }
    let (nn_name, nn_no_inherit) = notnull.unwrap_or((None, false));

    // `COLLATE "name"` decoration on the column: PG rejects unknown names
    // and non-collatable types. The collation oid lands on pg_attribute.
    let collation =
        column_collation(interp, cd, type_oid)?.or_else(|| type_collation(interp, type_oid));
    check_not_setof(cd)?;

    Ok(ParsedColumn {
        name: cd.colname.clone(),
        type_oid,
        typmod,
        not_null,
        has_default: saw_default || saw_identity || saw_generated,
        generated,
        identity,
        collation,
        uncertain_collation: false,
        owned_sequence: if identity.is_some() {
            Some(crate::pg_catalog::DepType::Internal)
        } else if is_serial {
            Some(crate::pg_catalog::DepType::Auto)
        } else {
            None
        },
        compression: (!cd.compression.is_empty()).then(|| cd.compression.clone()),
        storage: None,
        identity_options,
        sequence_of_column_type: true,
        nn_local: not_null,
        nn_name,
        nn_no_inherit,
        nn_inhcount: 0,
        nn_inh_name: None,
        is_local: true,
        inhcount: 0,
        local_default: saw_default || saw_generated,
        inherited_default: None,
        bogus_default: false,
    })
}

/// ATExecAddIdentity / ATExecSetIdentity / ATExecDropIdentity: a
/// partitioned table's identity is its partitions' too, so it changes only
/// through the whole tree — neither under ONLY nor on a partition directly.
fn check_identity_recursion(
    interp: &PgCatalog,
    relid: PgClassOid,
    rec: inherit::Recursion,
    only_msg: &str,
    partition_msg: &str,
) -> Result<(), DdlError> {
    let partitioned = interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Partitioned);
    if partitioned && !rec.recurse {
        return Err(DdlError::Parse(format!(
            "{only_msg} (Do not specify the ONLY keyword.)"
        )));
    }
    if !rec.recursing && super::inherit_cmd::is_partition(interp, relid) {
        return Err(DdlError::Parse(partition_msg.to_owned()));
    }
    Ok(())
}

/// The partitions an identity change of `relid` reaches (not a regular
/// inheritance child's: identity isn't inherited there).
fn identity_partitions(
    interp: &PgCatalog,
    relid: PgClassOid,
    rec: inherit::Recursion,
) -> Vec<PgClassOid> {
    if rec.recurse && interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Partitioned) {
        inherit::children_of(interp, relid)
    } else {
        Vec::new()
    }
}

pub(crate) fn set_identity(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
) -> Result<(), DdlError> {
    let Some(def) = cmd.def.as_ref() else {
        return Ok(());
    };
    if matches!(def, ast::Node::Constraint(_)) {
        check_identity_recursion(
            interp,
            relid,
            rec,
            "cannot add identity to a column of only the partitioned table",
            "cannot add identity to a column of a partition",
        )?;
    } else {
        check_identity_recursion(
            interp,
            relid,
            rec,
            "cannot change identity column of only the partitioned table",
            "cannot change identity column of a partition",
        )?;
    }

    // `ALTER COLUMN x ADD GENERATED <kind> AS IDENTITY` parses with
    // `def = Constraint{contype=Identity, generated_when=…}`. The
    // `SET GENERATED <kind>` form parses with `def = List<DefElem>` where
    // one DefElem has `defname = "generated"` and `arg = Integer('a' | 'd')`.
    let new_identity = match def {
        ast::Node::Constraint(c) if c.contype == ConstrType::ConstrIdentity => {
            match c.generated_when.as_str() {
                "a" => Some(AttIdentity::Always),
                "d" => Some(AttIdentity::ByDefault),
                _ => Some(AttIdentity::ByDefault),
            }
        }
        ast::Node::List(list) => {
            // ATExecSetIdentity: SET GENERATED once.
            let mut found = None;
            for item in &list.items {
                if let Some(ast::Node::DefElem(de)) = item.as_ref()
                    && de.defname == "generated"
                {
                    if found.is_some() {
                        return Err(DdlError::Parse("conflicting or redundant options".into()));
                    }
                    found = Some(match de.arg.as_ref() {
                        Some(ast::Node::Integer(i)) if i.ival as u8 == b'a' => AttIdentity::Always,
                        _ => AttIdentity::ByDefault,
                    });
                }
            }
            found
        }
        _ => return Ok(()),
    };

    let is_add = matches!(def, ast::Node::Constraint(_));
    // transformAlterTableStmt checks an added identity's type (a system
    // column's is never an integer) before ATExecAddIdentity sees the
    // column.
    if interp.attribute_by_name(relid, &cmd.name).is_none()
        && super::is_system_column_of(interp, relid, &cmd.name)
    {
        if is_add {
            return Err(DdlError::Parse(
                "identity column type must be smallint, integer, or bigint".into(),
            ));
        }
        super::check_not_system_column(interp, relid, &cmd.name)?;
    }
    // transformAlterTableStmt's generateSerialExtraStmts makes the
    // identity's sequence of the column's type, which DefineSequence's
    // init_params refuses unless it is an integer one — a domain over one
    // too — before ATExecAddIdentity looks at the column.
    if is_add
        && let Some(attr) = interp.attribute_by_name(relid, &cmd.name)
        && ![
            crate::pg_catalog::oid::INT2,
            crate::pg_catalog::oid::INT4,
            crate::pg_catalog::oid::INT8,
        ]
        .contains(&attr.atttypid)
    {
        return Err(DdlError::Parse(
            "identity column type must be smallint, integer, or bigint".into(),
        ));
    }
    let rel = relname_of(interp, relid);
    // A view's columns are never declared NOT NULL (what the analyzer
    // infers of them aside).
    let is_view = interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::View);
    // ATExecAddIdentity: the column's not-null constraint must be valid.
    if is_add
        && let Some(attr) = interp.attribute_by_name(relid, &cmd.name)
        && attr.attnotnull
        && let Some(con) = inherit::not_null_constraint(interp, relid, attr.attnum)
        && !con.convalidated
    {
        return Err(DdlError::Parse(format!(
            "incompatible NOT VALID constraint \"{}\" on relation \"{rel}\" (You might need to \
             validate it using ALTER TABLE ... VALIDATE CONSTRAINT.)",
            con.conname
        )));
    }
    let Some(attrs) = interp.pg_attribute.get_mut(&relid) else {
        return Err(DdlError::TableNotFound(format!(
            "relation \"{rel}\" does not exist"
        )));
    };
    let Some(col) = attrs.iter_mut().find(|c| c.attname == cmd.name) else {
        return Err(DdlError::Parse(format!(
            "column \"{}\" of relation \"{rel}\" does not exist",
            cmd.name
        )));
    };
    // ATExecAddIdentity / ATExecSetIdentity (tablecmds.c).
    if is_add {
        if !col.attnotnull || is_view {
            return Err(DdlError::Parse(format!(
                "column \"{}\" of relation \"{rel}\" must be declared NOT NULL before \
                 identity can be added",
                cmd.name
            )));
        }
        if col.attidentity.is_some() {
            return Err(DdlError::Parse(format!(
                "column \"{}\" of relation \"{rel}\" is already an identity column",
                cmd.name
            )));
        }
        if col.atthasdef {
            return Err(DdlError::Parse(format!(
                "column \"{}\" of relation \"{rel}\" already has a default value",
                cmd.name
            )));
        }
    } else if col.attidentity.is_none() {
        return Err(DdlError::Parse(format!(
            "column \"{}\" of relation \"{rel}\" is not an identity column",
            cmd.name
        )));
    }
    let attnum = col.attnum;
    if let Some(new_identity) = new_identity {
        col.attidentity = Some(new_identity);
        col.atthasdef = true;
    }
    // ATExecSetIdentity: the other options alter the identity sequence
    // (AlterSequence's init_params).
    if let ast::Node::List(list) = def {
        let options: Vec<Option<typedpg_pg_query::ast::Node>> = list
            .items
            .iter()
            .filter(|o| {
                !matches!(o.as_ref(), Some(ast::Node::DefElem(de)) if de.defname == "generated")
            })
            .cloned()
            .collect();
        for seq in crate::ddl::sequences::identity_sequences(interp, relid, attnum) {
            let current = interp.sequence_params.get(&seq).copied();
            let params = crate::ddl::seqparams::init_params(
                interp,
                &options,
                Some(
                    current.unwrap_or(crate::ddl::seqparams::SeqParams::defaults(
                        crate::pg_catalog::oid::INT8,
                    )),
                ),
            )?;
            interp.sequence_params.insert(seq, params);
        }
    }
    if is_add && !rec.recursing {
        let options = match def {
            ast::Node::Constraint(c) => c.options.clone(),
            _ => Vec::new(),
        };
        let owner = interp.owner_of(crate::ddl::acl::AclObject::Relation(relid));
        crate::ddl::sequences::create_owned_sequence(
            interp,
            relid,
            attnum,
            crate::pg_catalog::DepType::Internal,
            &options,
            true,
            owner,
        )?;
    }
    for child in identity_partitions(interp, relid, rec) {
        set_identity(interp, child, cmd, rec.child())?;
    }
    Ok(())
}

pub(crate) fn drop_identity(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
) -> Result<(), DdlError> {
    check_identity_recursion(
        interp,
        relid,
        rec,
        "cannot drop identity from a column of only the partitioned table",
        "cannot drop identity from a column of a partition",
    )?;
    super::check_not_system_column(interp, relid, &cmd.name)?;
    let rel = relname_of(interp, relid);
    let Some(attrs) = interp.pg_attribute.get_mut(&relid) else {
        return Err(DdlError::TableNotFound(format!(
            "relation \"{rel}\" does not exist"
        )));
    };
    let Some(col) = attrs.iter_mut().find(|c| c.attname == cmd.name) else {
        if cmd.missing_ok {
            return Ok(());
        }
        return Err(DdlError::Parse(format!(
            "column \"{}\" of relation \"{rel}\" does not exist",
            cmd.name
        )));
    };
    if col.attidentity.take().is_none() {
        if cmd.missing_ok {
            return Ok(());
        }
        return Err(DdlError::Parse(format!(
            "column \"{}\" of relation \"{rel}\" is not an identity column",
            cmd.name
        )));
    }
    col.atthasdef = false;
    let attnum = col.attnum;
    // The identity sequence is internal to the column and goes with it.
    for seq in crate::ddl::sequences::identity_sequences(interp, relid, attnum) {
        crate::ddl::drop::drop_relation_by_oid(interp, seq);
    }
    for child in identity_partitions(interp, relid, rec) {
        drop_identity(interp, child, cmd, rec.child())?;
    }
    Ok(())
}

/// `ALTER TABLE ... ADD COLUMN` (`ATExecAddColumn`). Recurses into the
/// children, where a same-named column is merged (the types must agree)
/// instead of added; `ONLY` is refused while children exist.
pub(crate) fn add_column(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
) -> Result<(), DdlError> {
    add_column_to(interp, relid, cmd, rec)
}

/// [`add_column`] for one relation of the recursion.
fn add_column_to(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
) -> Result<(), DdlError> {
    let Some(def) = cmd.def.as_ref() else {
        return Ok(());
    };
    let ast::Node::ColumnDef(cd) = def else {
        return Ok(());
    };
    // ATExecAddColumn: a partition's columns are its parent's.
    if !rec.recursing && super::inherit_cmd::is_partition(interp, relid) {
        return Err(DdlError::Parse("cannot add column to a partition".into()));
    }
    // IF NOT EXISTS skips an existing column before its definition (type,
    // collation, default, constraints) is looked at.
    if cmd.missing_ok && !rec.recursing && interp.attribute_by_name(relid, &cd.colname).is_some() {
        return Ok(());
    }
    // DefineIndex, for a column constraint's USING INDEX TABLESPACE (of a
    // column IF NOT EXISTS didn't skip).
    for c in &cd.constraints {
        if let Some(ast::Node::Constraint(c)) = c.as_ref() {
            super::check_tablespace_placement(interp, &c.indexspace)?;
        }
    }
    let children = inherit::children_of(interp, relid);

    let cx = ColumnContext {
        partitioned: interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Partitioned),
        ..ColumnContext::default()
    };
    let col = parse_column_def(interp, &relname_of(interp, relid), cd, &[], cx)?;
    let default_type = match column_default_expr(cd) {
        Some(expr) => Some(crate::ddl::defaults::check_default(
            interp,
            expr,
            &cd.colname,
            col.type_oid,
            col.typmod,
        )?),
        // serial: `DEFAULT nextval(...)`, a bigint.
        None if col.owned_sequence == Some(crate::pg_catalog::DepType::Auto) => {
            Some(crate::pg_catalog::oid::INT8)
        }
        None => None,
    };

    if let Some(existing) = interp.attribute_by_name(relid, &cd.colname).cloned() {
        if rec.recursing {
            // Merge into the child's own column.
            if existing.atttypid != col.type_oid || existing.atttypmod != col.typmod {
                return Err(DdlError::Parse(format!(
                    "child table \"{}\" has different type for column \"{}\"",
                    relname_of(interp, relid),
                    cd.colname
                )));
            }
            if let Some(attrs) = interp.pg_attribute.get_mut(&relid)
                && let Some(a) = attrs.iter_mut().find(|a| a.attnum == existing.attnum)
            {
                a.attinhcount += 1;
            }
            return Ok(());
        }
        if cmd.missing_ok {
            return Ok(());
        }
        return Err(DdlError::DuplicateObject(column_exists_msg(
            interp,
            relid,
            &cd.colname,
        )));
    }
    // transformColumnDefinition, for the table the statement names (an
    // inheritance child, a foreign one too, takes no such constraint):
    // a foreign table has no index.
    if !rec.recursing
        && interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::ForeignTable)
    {
        for c in &cd.constraints {
            if let Some(ast::Node::Constraint(c)) = c.as_ref() {
                check_foreign_table_constraint(c)?;
            }
        }
    }
    // ATExecAddColumn, once the name is free (or IF NOT EXISTS skipped the
    // column) and the definition transformed: ONLY may not leave the
    // children without it.
    if !rec.recurse && !children.is_empty() {
        return Err(DdlError::Parse(
            "column must be added to child tables too".into(),
        ));
    }

    // ATExecAddColumn: regular inheritance children don't inherit an
    // identity column, so one can't be added recursively to a table that
    // has some (partitions do share it).
    if col.identity.is_some() && rec.recurse && !cx.partitioned && !children.is_empty() {
        return Err(DdlError::Parse(
            "cannot recursively add identity column to table that has child tables".into(),
        ));
    }

    // check_for_column_name_collision: a system column's name is taken even
    // under IF NOT EXISTS (a composite type has no system columns).
    let relkind = interp.pg_class.get(&relid).map(|c| c.relkind);
    if relkind != Some(RelKind::CompositeType) {
        super::check_system_column_name(&cd.colname)?;
    }

    // ATExecAddColumn: a column with a default — or a constrained domain
    // type, whose NULL default is checked — rewrites a table's rows. A
    // DEFAULT that is a null constant is no default.
    let null_default = column_default_expr(cd).is_some_and(|e| {
        crate::ddl::defaults::is_null_default(interp, e, col.type_oid, col.typmod)
    });
    if interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Table)
        && ((col.has_default && !null_default) || domain_has_constraints(interp, col.type_oid))
        && let Some(row_type) = interp.pg_class.get(&relid).and_then(|c| c.reltype)
    {
        find_composite_type_dependencies(interp, row_type, relid)?;
    }
    // ATExecAddColumn: BuildDescForRelation's STORAGE and COMPRESSION.
    let (storage, compression) =
        super::column_options::check_column_def_options(interp, cd, col.type_oid)?;
    // ATExecAddColumn: CheckAttributeType, within the relation's row type.
    super::generated::check_attribute_type(
        interp,
        &col.name,
        col.type_oid,
        interp.pg_class.get(&relid).and_then(|c| c.reltype),
        col.generated == Some(AttGenerated::Virtual),
    )?;
    // A column added to an inheritance child is inherited; one ALTER TYPE
    // ... CASCADE adds to a typed table is its own (ATTypedTableRecursion
    // passes the column definition as written).
    let inherited = rec.recursing && !interp.typed_tables.contains_key(&relid);
    // relnatts + 1: past the dropped columns too.
    let next_attnum = interp
        .attributes_of(relid)
        .iter()
        .map(|a| a.attnum)
        .chain(interp.attnum_high_water.get(&relid).copied())
        .max()
        .unwrap_or(0)
        + 1;
    interp.insert_pg_attribute(PgAttribute {
        attrelid: relid,
        attname: col.name.clone(),
        atttypid: col.type_oid,
        attnum: next_attnum,
        attnotnull: false,
        atthasdef: col.has_default && !null_default,
        attgenerated: col.generated,
        atttypmod: col.typmod,
        // Identity is not inherited by regular children, but partitions
        // share it.
        attidentity: col
            .identity
            .filter(|_| !rec.recursing || super::inherit_cmd::is_partition(interp, relid)),
        attcollation: col.collation,
        attislocal: !inherited,
        attinhcount: i16::from(inherited),
    });
    if let Some(storage) = storage {
        super::column_options::record_attr_storage(interp, relid, next_attnum, storage);
    }
    super::column_options::record_attr_compression(interp, relid, next_attnum, compression);
    if let Some(default_type) = default_type.filter(|_| !null_default) {
        interp
            .attr_default_types
            .insert((relid, next_attnum), default_type);
        interp.attr_default_exprs.insert(
            (relid, next_attnum),
            match column_default_expr(cd) {
                Some(expr) => super::check_inherit::StoredExpr::written(expr),
                None => super::check_inherit::StoredExpr::Serial(relid, next_attnum),
            },
        );
    }
    // ATExecAddColumn evaluates a stored column's default for the rows the
    // table has (its missing value, or the rewrite), planning it first:
    // what the planner folds of it, converted to the column's type, fails
    // the statement, rows or not.
    if col.generated.is_none()
        && interp
            .pg_class
            .get(&relid)
            .is_some_and(|c| c.relkind == crate::pg_catalog::RelKind::Table)
        && let Some(attr) = interp.attribute_by_name(relid, &col.name)
        && let Some(e) =
            crate::expr::with_plan_time_checks(|| crate::resolve::default_fold_error(attr, interp))
    {
        return Err(DdlError::UnsupportedDdl(e.to_string()));
    }
    crate::ddl::defaults::record_default_dependencies(
        interp,
        relid,
        next_attnum,
        column_default_expr(cd).filter(|_| !null_default).flatten(),
    );
    if !rec.recursing
        && let Some(deptype) = col.owned_sequence
    {
        let owner = interp.owner_of(crate::ddl::acl::AclObject::Relation(relid));
        crate::ddl::sequences::create_owned_sequence(
            interp,
            relid,
            next_attnum,
            deptype,
            &col.identity_options,
            col.sequence_of_column_type,
            owner,
        )?;
    }
    // The generation expression, now that the column exists.
    for c_node in &cd.constraints {
        if let Some(ast::Node::Constraint(c)) = c_node.as_ref()
            && c.contype == ConstrType::ConstrGenerated
            && c.raw_expr.is_some()
            && let Some(kind) = col.generated
        {
            let cooked = super::generated::cook_generation_expr(
                interp,
                relid,
                &col.name,
                col.type_oid,
                kind,
                c.raw_expr.as_ref(),
            )?;
            cooked.record(interp, relid, next_attnum);
        }
    }
    // ATExecAddColumn: the rows are rewritten (rather than given a missing
    // value) for a stored generated column, an identity or serial column,
    // a domain type with constraints, or a volatile default.
    if interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Table)
        && (col.generated == Some(AttGenerated::Stored)
            || col.identity.is_some()
            || col.owned_sequence.is_some()
            || domain_has_constraints(interp, col.type_oid)
            || column_default_expr(cd)
                .filter(|_| col.has_default && !null_default)
                .is_some_and(|e| expression_is_volatile(interp, relid, e)))
    {
        crate::ddl::indexes::table_rewritten(interp, relid);
        super::toast::heap_rewritten(interp, relid);
    }
    for child in children {
        add_column_to(interp, child, cmd, rec.child())?;
    }
    // The column's constraints run as later subcommands
    // (transformAlterTableStmt), once every child has the column: its
    // not-null constraint first (AT_PASS_ADD_CONSTR), reaching the children.
    if !rec.recursing {
        if col.not_null {
            inherit::add_not_null(
                interp,
                relid,
                &col.name,
                inherit::NotNullSpec {
                    name: col.nn_name.as_deref(),
                    no_inherit: col.nn_no_inherit,
                    not_valid: false,
                },
                inherit::Recursion {
                    recurse: rec.recurse,
                    recursing: false,
                },
            )?;
        }
        add_column_constraints(interp, relid, cd, rec.recurse)?;
        // transformColumnDefinition: the column's generic options are an
        // ALTER FOREIGN TABLE ... ALTER COLUMN ... OPTIONS run afterwards.
        super::column_generic_options_stmt(interp, relid, &cd.colname, &cd.fdwoptions)?;
    }
    Ok(())
}

pub(crate) fn drop_column(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
) -> Result<(), DdlError> {
    // ATExecDropColumn collects the column and every child copy it takes
    // along, then `performMultipleDeletions`: with more than one object,
    // a blocked drop reports no original object (`reportDependentObjects`).
    if rec.recursing {
        return drop_column_and_children(interp, relid, cmd, rec);
    }
    // Deleted together, the copies' own objects (a copied serial default
    // on the parent's sequence) block nothing either.
    let mut copies = Vec::new();
    if rec.recurse {
        let mut pending = vec![relid];
        while let Some(parent) = pending.pop() {
            for child in inherit::children_of(interp, parent) {
                if let Some(c) = interp.attribute_by_name(child, &cmd.name)
                    && c.attinhcount == 1
                    && !c.attislocal
                {
                    copies.push(ObjectAddress::column(child, c.attnum));
                    pending.push(child);
                }
            }
        }
    }
    let several = !copies.is_empty();
    let mut targets = crate::ddl::depend::drop_targets();
    targets.extend(copies);
    let result = crate::ddl::depend::with_drop_targets(targets, || {
        drop_column_and_children(interp, relid, cmd, rec)
    });
    if several {
        result.map_err(crate::ddl::depend::multiple_targets_message)
    } else {
        result
    }
}

fn drop_column_and_children(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
) -> Result<(), DdlError> {
    let Some(target) = interp.attribute_by_name(relid, &cmd.name).cloned() else {
        // ATExecDropColumn: a system column is found (IF EXISTS doesn't
        // skip it) and can't be dropped.
        if super::is_system_column_of(interp, relid, &cmd.name) {
            return Err(DdlError::UnsupportedDdl(format!(
                "cannot drop system column \"{}\"",
                cmd.name
            )));
        }
        if cmd.missing_ok {
            return Ok(());
        }
        return Err(DdlError::Parse(column_not_found_msg(
            interp, relid, &cmd.name,
        )));
    };
    // ATExecDropColumn: an inherited column only goes away with its parent.
    if !rec.recursing && target.attinhcount > 0 {
        return Err(DdlError::Parse(format!(
            "cannot drop inherited column \"{}\"",
            cmd.name
        )));
    }
    if in_partition_key(interp, relid, target.attnum) {
        return Err(DdlError::Parse(format!(
            "cannot drop column \"{}\" because it is part of the partition key of relation \
             \"{}\"",
            cmd.name,
            relname_of(interp, relid)
        )));
    }

    // ATExecDropColumn: a partition's columns are its parent's.
    if !rec.recurse
        && interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Partitioned)
        && !inherit::children_of(interp, relid).is_empty()
    {
        return Err(DdlError::Parse(
            "cannot drop column from only the partitioned table when partitions exist (Do not \
             specify the ONLY keyword.)"
                .into(),
        ));
    }

    let cascade = matches!(cmd.behavior, DropBehavior::DropCascade);

    // Find dependent views from pg_depend.
    let dependent_views = views::find_views_depending_on_column(interp, relid, &cmd.name);
    if !dependent_views.is_empty() && !cascade {
        // getObjectDescription: "column b of composite type comp" for an
        // attribute of a composite type.
        let column = crate::ddl::depend::describe(
            interp,
            crate::ddl::depend::ObjectAddress::column(relid, target.attnum),
        );
        return Err(DdlError::DependencyError(format!(
            "cannot drop {column} because other objects depend on it ({})",
            crate::ddl::drop::view_dependent_detail(interp, dependent_views[0], &column),
        )));
    }

    // A generated column reading this one depends on it (through its
    // pg_attrdef entry): it needs CASCADE, and goes with it.
    let generated_dependents: Vec<String> = {
        let mut deps: Vec<(i16, String)> = interp
            .generated_refs
            .iter()
            .filter(|((rel, attnum), refs)| {
                *rel == relid && *attnum != target.attnum && refs.contains(&target.attnum)
            })
            .filter_map(|((_, attnum), _)| {
                interp
                    .attributes_of(relid)
                    .iter()
                    .find(|a| a.attnum == *attnum)
                    .map(|a| (a.attnum, a.attname.clone()))
            })
            .collect();
        deps.sort();
        deps.into_iter().map(|(_, name)| name).collect()
    };
    if let Some(first) = generated_dependents.first()
        && !cascade
    {
        let relname = crate::ddl::depend::relation_display_name(interp, relid);
        return Err(DdlError::DependencyError(format!(
            "cannot drop column {} of table {relname} because other objects depend on it \
             (column {first} of table {relname} depends on column {} of table {relname})",
            cmd.name, cmd.name,
        )));
    }
    for dependent in &generated_dependents {
        let drop_dependent = AlterTableCmd {
            name: dependent.clone(),
            missing_ok: true,
            ..cmd.clone()
        };
        drop_column(interp, relid, &drop_dependent, rec)?;
    }
    interp.generated_refs.remove(&(relid, target.attnum));
    crate::ddl::depend::drop_column_dependents(interp, relid, target.attnum, cascade)?;

    // Resolve the column's attnum *before* we touch anything — both the
    // FK protection and the children-cascade need it.
    let target_attnum = interp
        .attributes_of(relid)
        .iter()
        .find(|a| a.attname == cmd.name)
        .map(|a| a.attnum);

    // PG also blocks DROP COLUMN when a `pg_constraint` row references
    // it (PK/UNIQUE on this relation, or an FK on another relation whose
    // target column matches), or when a `pg_index` row's `indkey` contains
    // the attnum. CHECK constraints local to the column are *not* blockers
    // — PG silently drops them along with the column. Without CASCADE we
    // surface the same error PG does.
    if let Some(an) = target_attnum {
        // PG only blocks DROP COLUMN when there's an *external* dependency
        // — an FK in some *other* table that points at this column (or any
        // view, handled above). Everything local to the column on the
        // *same* relation (PK, UNIQUE, CHECK, FK source side, indexes) is
        // dropped silently along with the column, no CASCADE needed. This
        // matches PG's `dropdb` cascade-only-external semantics.
        // A self-referencing FK pointing at this column is external too
        // (it depends on the referenced key's index), unless the column is
        // also its source: then it goes with the column like any local FK.
        let references_column = |c: &crate::pg_catalog::PgConstraint| {
            matches!(c.contype, ConType::ForeignKey)
                && c.confrelid == Some(relid)
                && c.confkey.contains(&an)
                && (c.conrelid != relid || !c.conkey.contains(&an))
        };
        let mut blockers: Vec<(String, PgClassOid)> = Vec::new();
        for c in interp.pg_constraint.values() {
            // FKs referencing this column from other tables, or from this
            // one through other columns.
            if references_column(c) {
                blockers.push((c.conname.clone(), c.conrelid));
            }
        }
        let dependent_indexes: Vec<PgClassOid> = interp
            .pg_index
            .values()
            .filter(|i| i.indrelid == relid && i.indkey.contains(&an))
            .map(|i| i.indexrelid)
            .collect();
        if let Some((fk, fk_table)) = blockers.first()
            && !cascade
        {
            let relname = crate::ddl::depend::relation_display_name(interp, relid);
            // `constraint c_x_fkey on table c depends on column x of table t`.
            return Err(DdlError::DependencyError(format!(
                "cannot drop column {} of table {relname} because other objects depend on it \
                 (constraint {fk} on table {} depends on column {} of table {relname})",
                cmd.name,
                crate::ddl::depend::relation_display_name(interp, *fk_table),
                cmd.name,
            )));
        }
        // Drop everything local to this column on this relation —
        // PK/UNIQUE/CHECK constraints, FK source side, and indexes —
        // regardless of CASCADE. PG treats these as part of the column.
        // External FKs (in other tables) only fall away under CASCADE.
        // A constraint whose index goes (through an INCLUDE column) goes
        // too.
        let index_names: Vec<String> = dependent_indexes
            .iter()
            .filter_map(|i| interp.pg_class.get(i).map(|c| c.relname.clone()))
            .collect();
        let always_drop: Vec<_> = interp
            .pg_constraint
            .values()
            .filter(|c| {
                c.conrelid == relid
                    && (c.conkey.contains(&an)
                        || (matches!(
                            c.contype,
                            ConType::PrimaryKey | ConType::Unique | ConType::Exclusion
                        ) && index_names.contains(&c.conname)))
            })
            .map(|c| c.oid)
            .collect();
        // What depends on those constraints in turn (a stored INSERT ... ON
        // CONFLICT ON CONSTRAINT, a query relying on a primary key for its
        // GROUP BY) needs CASCADE, and goes with them.
        let column_desc = crate::ddl::depend::describe(
            interp,
            crate::ddl::depend::ObjectAddress::column(relid, an),
        );
        for &oid in &always_drop {
            crate::ddl::depend::drop_member_dependents(
                interp,
                crate::ddl::depend::ObjectAddress::new(
                    crate::ddl::depend::PG_CONSTRAINT_RELID,
                    oid.into_nonzero(),
                    0,
                ),
                &column_desc,
                cascade,
            )?;
        }
        for oid in always_drop {
            interp.pg_constraint.remove(&oid);
        }
        for &idx_oid in &dependent_indexes {
            interp.remove_pg_index(idx_oid);
            interp.remove_pg_class(idx_oid);
            let obj = crate::oid::PgGenericOid::from_nonzero(idx_oid.into_nonzero());
            interp.remove_dependencies_of(crate::pg_catalog::PG_CLASS_RELID, obj);
            interp.remove_dependencies_on(crate::pg_catalog::PG_CLASS_RELID, obj);
        }

        if cascade && !blockers.is_empty() {
            // CASCADE: drop the external FKs (in other tables, or
            // self-referencing through other columns) that reference this
            // column. Local stuff was already removed above.
            let to_drop_constraints: Vec<_> = interp
                .pg_constraint
                .values()
                .filter(|c| references_column(c))
                .map(|c| c.oid)
                .collect();
            for oid in to_drop_constraints {
                interp.pg_constraint.remove(&oid);
            }
        }
    }

    if !dependent_views.is_empty() {
        views::drop_views(interp, &dependent_views);
    }

    if let Some(an) = target_attnum {
        for seq in crate::ddl::sequences::owned_sequences(interp, relid, Some(an)) {
            crate::ddl::drop::drop_relation_by_oid(interp, seq);
        }
    }

    interp.attr_default_types.remove(&(relid, target.attnum));
    interp.attr_default_exprs.remove(&(relid, target.attnum));
    interp.attr_storage.remove(&(relid, target.attnum));
    interp.attr_compression.remove(&(relid, target.attnum));
    interp.acls.forget_column(relid, target.attnum);
    interp.foreign_data.forget_column(relid, target.attnum);
    crate::ddl::statistics::drop_column_statistics(interp, relid, target.attnum);
    crate::ddl::defaults::forget_default_dependencies(interp, relid, target.attnum);
    if let Some(attrs) = interp.pg_attribute.get_mut(&relid) {
        attrs.retain(|a| a.attname != cmd.name);
    }

    // Children (ATExecDropColumn's recursion): a column inherited only from
    // this parent goes too; one that is also local or inherited from another
    // parent stays, with one inheritance fewer. Under ONLY the children's
    // copies become local.
    for child in inherit::children_of(interp, relid) {
        let Some(child_col) = interp.attribute_by_name(child, &cmd.name).cloned() else {
            continue;
        };
        if rec.recurse && child_col.attinhcount == 1 && !child_col.attislocal {
            drop_column(interp, child, cmd, rec.child())?;
        } else if let Some(attrs) = interp.pg_attribute.get_mut(&child)
            && let Some(a) = attrs.iter_mut().find(|a| a.attnum == child_col.attnum)
        {
            a.attinhcount = (a.attinhcount - 1).max(0);
            if !rec.recurse {
                a.attislocal = true;
            }
        }
    }

    Ok(())
}

/// `ALTER COLUMN c { SET | DROP } DEFAULT`, recursing into the children
/// unless `ONLY` (`ATSimpleRecursion`).
pub(crate) fn set_default(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
) -> Result<(), DdlError> {
    super::check_not_system_column(interp, relid, &cmd.name)?;
    let attr = interp.attribute_by_name(relid, &cmd.name).cloned();
    // ATExecColumnDefault: an identity or generated column's default is
    // its identity / generation expression.
    if let Some(attr) = &attr {
        let relname = relname_of(interp, relid);
        if attr.attidentity.is_some() {
            let hint = if cmd.def.is_none() {
                " (Use ALTER TABLE ... ALTER COLUMN ... DROP IDENTITY instead.)"
            } else {
                ""
            };
            return Err(DdlError::Parse(format!(
                "column \"{}\" of relation \"{relname}\" is an identity column{hint}",
                cmd.name
            )));
        }
        if let Some(kind) = attr.attgenerated {
            let hint = match (cmd.def.is_some(), kind) {
                (true, _) => " (Use ALTER TABLE ... ALTER COLUMN ... SET EXPRESSION instead.)",
                (false, AttGenerated::Stored) => {
                    " (Use ALTER TABLE ... ALTER COLUMN ... DROP EXPRESSION instead.)"
                }
                (false, AttGenerated::Virtual) => "",
            };
            return Err(DdlError::Parse(format!(
                "column \"{}\" of relation \"{relname}\" is a generated column{hint}",
                cmd.name
            )));
        }
    }
    // ATExecColumnDefault → AddRelationNewConstraints: a default cooking
    // to a null constant is stored as none (the column's default is NULL).
    let mut stored = cmd.def.is_some().then_some(cmd.def.as_ref());
    if let Some(attr) = &attr {
        if let Some(expr) = stored {
            let default_type = crate::ddl::defaults::check_default(
                interp,
                expr,
                &cmd.name,
                attr.atttypid,
                attr.atttypmod,
            )?;
            if crate::ddl::defaults::is_null_default(interp, expr, attr.atttypid, attr.atttypmod) {
                stored = None;
            } else {
                interp
                    .attr_default_types
                    .insert((relid, attr.attnum), default_type);
                interp.attr_default_exprs.insert(
                    (relid, attr.attnum),
                    super::check_inherit::StoredExpr::written(expr),
                );
            }
        }
        if stored.is_none() {
            interp.attr_default_types.remove(&(relid, attr.attnum));
            interp.attr_default_exprs.remove(&(relid, attr.attnum));
        }
        crate::ddl::defaults::record_default_dependencies(
            interp,
            relid,
            attr.attnum,
            stored.flatten(),
        );
    }
    if rec.recurse {
        for child in inherit::children_of(interp, relid) {
            if interp.attribute_by_name(child, &cmd.name).is_some() {
                set_default(interp, child, cmd, rec.child())?;
            }
        }
    }
    let rel = relname_of(interp, relid);
    let Some(attrs) = interp.pg_attribute.get_mut(&relid) else {
        return Err(DdlError::TableNotFound(format!(
            "relation \"{rel}\" does not exist"
        )));
    };
    let Some(col) = attrs.iter_mut().find(|c| c.attname == cmd.name) else {
        return Err(DdlError::Parse(format!(
            "column \"{}\" of relation \"{rel}\" does not exist",
            cmd.name
        )));
    };
    col.atthasdef = stored.is_some();
    Ok(())
}

/// `ALTER COLUMN c TYPE t` (`ATPrepAlterColumnType`): an inherited column
/// is only retyped through its parent, and the parent's change reaches every
/// child (`ONLY` is refused while a child has the column).
pub(crate) fn alter_column_type(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
) -> Result<(), DdlError> {
    let Some(def) = cmd.def.as_ref() else {
        return Ok(());
    };
    let ast::Node::ColumnDef(cd) = def else {
        return Ok(());
    };
    super::check_not_system_column(interp, relid, &cmd.name)?;
    // transformAlterTableStmt: an identity column's sequence gets an ALTER
    // SEQUENCE ... AS <new type> that runs first (not for a partition,
    // whose identity sequence is its parent's).
    if !rec.recursing
        && !super::inherit_cmd::is_partition(interp, relid)
        && let Some(attr) = interp.attribute_by_name(relid, &cmd.name).cloned()
        && attr.attidentity.is_some()
        && let Some(tn) = cd.type_name.as_ref()
    {
        let new_type = lookup_type_name(tn, interp)?;
        use crate::pg_catalog::oid;
        if !matches!(new_type, oid::INT2 | oid::INT4 | oid::INT8) {
            return Err(DdlError::UnsupportedDdl(
                "identity column type must be smallint, integer, or bigint".into(),
            ));
        }
        let as_type = Some(typedpg_pg_query::ast::Node::DefElem(NodeBox::new(
            typedpg_pg_query::ast::DefElem {
                defname: "as".into(),
                arg: Some(typedpg_pg_query::ast::Node::TypeName(tn.clone())),
                ..Default::default()
            },
        )));
        for seq in crate::ddl::sequences::identity_sequences(interp, relid, attr.attnum) {
            let current = interp.sequence_params.get(&seq).copied();
            let params = crate::ddl::seqparams::init_params(
                interp,
                std::slice::from_ref(&as_type),
                Some(current.unwrap_or(crate::ddl::seqparams::SeqParams::defaults(attr.atttypid))),
            )?;
            interp.sequence_params.insert(seq, params);
        }
    }
    // ATPrepAlterColumnType: USING would contradict the generation
    // expression.
    if let Some(attr) = interp.attribute_by_name(relid, &cmd.name)
        && attr.attgenerated.is_some()
        && cd.raw_default.is_some()
    {
        return Err(DdlError::Parse(format!(
            "cannot specify USING when altering type of generated column (Column \"{}\" is a \
             generated column.)",
            cmd.name
        )));
    }
    if let Some(attr) = interp.attribute_by_name(relid, &cmd.name)
        && !rec.recursing
        && attr.attinhcount > 0
    {
        return Err(DdlError::Parse(format!(
            "cannot alter inherited column \"{}\"",
            cmd.name
        )));
    }
    if let Some(attr) = interp.attribute_by_name(relid, &cmd.name)
        && in_partition_key(interp, relid, attr.attnum)
    {
        return Err(DdlError::Parse(format!(
            "cannot alter column \"{}\" because it is part of the partition key of relation \
             \"{}\"",
            cmd.name,
            relname_of(interp, relid)
        )));
    }
    let children: Vec<PgClassOid> = inherit::children_of(interp, relid)
        .into_iter()
        .filter(|&c| interp.attribute_by_name(c, &cmd.name).is_some())
        .collect();
    if !rec.recurse && !children.is_empty() {
        return Err(DdlError::Parse(format!(
            "type of inherited column \"{}\" must be changed in child tables too",
            cmd.name
        )));
    }
    let new_type_oid = match cd.type_name.as_ref() {
        Some(tn) => crate::ddl::functions::typename_type_id(interp, tn)?,
        None => return Ok(()),
    };

    let new_typmod = match cd.type_name.as_ref() {
        Some(tn) => crate::typmod::encode(interp, new_type_oid, tn)?,
        None => None,
    };

    let attr = interp
        .attribute_by_name(relid, &cmd.name)
        .cloned()
        .ok_or_else(|| DdlError::Parse(column_not_found_msg(interp, relid, &cmd.name)))?;
    // GetColumnDefCollation: an explicit COLLATE, else the new type's
    // default — the old column's collation does not carry over.
    let new_collation = column_collation(interp, cd, new_type_oid)?
        .or_else(|| type_collation(interp, new_type_oid));

    // ATPrepAlterColumnType: CheckAttributeType, within the relation's row
    // type.
    super::generated::check_attribute_type(
        interp,
        &cmd.name,
        new_type_oid,
        interp.pg_class.get(&relid).and_then(|c| c.reltype),
        attr.attgenerated == Some(AttGenerated::Virtual),
    )?;
    // ATPrepAlterColumnType: a table's old value (or the USING expression)
    // must be assignment-coercible to the new type — a virtual column, and
    // any other relation kind (a composite type, a foreign table), stores
    // none to convert, and takes no USING.
    let stores_values = matches!(
        interp.pg_class.get(&relid).map(|c| c.relkind),
        Some(RelKind::Table | RelKind::Partitioned)
    );
    if attr.attgenerated != Some(AttGenerated::Virtual)
        && !stores_values
        && cd.raw_default.is_some()
    {
        return Err(DdlError::UnsupportedDdl(format!(
            "\"{}\" is not a table",
            interp
                .pg_class
                .get(&relid)
                .map_or("", |c| c.relname.as_str())
        )));
    }
    // A USING expression was checked by `prep_alter_column_using`, against
    // the table as it was before the statement.
    if !rec.recursing
        && attr.attgenerated != Some(AttGenerated::Virtual)
        && stores_values
        && cd.raw_default.is_none()
        && !crate::coerce::can_coerce(
            attr.atttypid,
            new_type_oid,
            crate::coerce::CoercionContext::Assignment,
            interp,
        )
    {
        return Err(DdlError::Parse(format!(
            "column \"{}\" cannot be cast automatically to type {}",
            cmd.name,
            format_type_for_message(interp, new_type_oid)
        )));
    }
    // ATExecAlterColumnType: an existing default is re-coerced too.
    if let Some(&default_type) = interp.attr_default_types.get(&(relid, attr.attnum))
        && !crate::coerce::can_coerce(
            default_type,
            new_type_oid,
            crate::coerce::CoercionContext::Assignment,
            interp,
        )
    {
        let what = if attr.attgenerated.is_some() {
            "generation expression"
        } else {
            "default"
        };
        return Err(DdlError::Parse(format!(
            "{what} for column \"{}\" cannot be cast automatically to type {}",
            cmd.name,
            format_type_for_message(interp, new_type_oid)
        )));
    }
    // RememberAllDependentForRebuilding: a generated column reading this
    // one pins its type.
    if let Some(((_, generated), _)) = interp
        .generated_refs
        .iter()
        .filter(|((rel, gen_attnum), refs)| {
            *rel == relid && *gen_attnum != attr.attnum && refs.contains(&attr.attnum)
        })
        .min_by_key(|((_, gen_attnum), _)| *gen_attnum)
    {
        let generated_name = interp
            .attributes_of(relid)
            .iter()
            .find(|a| a.attnum == *generated)
            .map(|a| a.attname.clone())
            .unwrap_or_default();
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot alter type of a column used by a generated column (Column \"{}\" is used \
             by generated column \"{generated_name}\".)",
            cmd.name
        )));
    }

    // The table's rewrite (or, without storage, this check now): no stored
    // column may hold its row type.
    if let Some(row_type) = interp.pg_class.get(&relid).and_then(|c| c.reltype) {
        find_composite_type_dependencies(interp, row_type, relid)?;
    }
    // ATPrepAlterColumnType's recursion: a descendant's column may not
    // also come from a parent outside the altered tree.
    if rec.recurse && !rec.recursing {
        let tree = inherit::all_inheritors(interp, relid);
        for &descendant in &tree[1..] {
            let numparents = interp
                .pg_inherits
                .iter()
                .filter(|h| h.inhrelid == descendant && tree.contains(&h.inhparent))
                .count() as i16;
            if interp
                .attribute_by_name(descendant, &cmd.name)
                .is_some_and(|a| a.attinhcount > numparents)
            {
                return Err(DdlError::Parse(format!(
                    "cannot alter inherited column \"{}\" of relation \"{}\"",
                    cmd.name,
                    relname_of(interp, descendant)
                )));
            }
        }
    }
    for child in children {
        alter_column_type(interp, child, cmd, rec.child())?;
    }
    let old_type_oid = attr.atttypid;

    // RememberAllDependentForRebuilding: a policy, trigger, rule or
    // SQL-standard function body reading the column isn't rebuilt.
    if let Some(dependent) =
        crate::ddl::coldeps::dependents_on_column(interp, relid, attr.attnum).first()
    {
        use crate::ddl::coldeps::Dependent;
        let what = match dependent {
            Dependent::Policy { .. } => "used in a policy definition",
            Dependent::Trigger { .. } => "used in a trigger definition",
            Dependent::Rule { .. } => "used by a view or rule",
            Dependent::Function(_) => "used by a function or procedure",
        };
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot alter type of a column {what} ({} depends on column \"{}\")",
            crate::ddl::coldeps::describe(interp, dependent),
            cmd.name
        )));
    }
    // RememberAllDependentForRebuilding: a publication's column list or
    // row filter naming the column isn't rebuilt either (PG words both as
    // the WHERE clause).
    let column = ObjectAddress::column(relid, attr.attnum);
    if let Some(publication) = interp.iter_pg_depend().find(|d| {
        d.classid == crate::ddl::depend::PG_PUBLICATION_REL_RELID
            && d.refclassid == crate::pg_catalog::PG_CLASS_RELID
            && d.refobjid == column.objid
            && d.refobjsubid == column.objsubid
    }) {
        let publication = ObjectAddress {
            classid: publication.classid,
            objid: publication.objid,
            objsubid: 0,
        };
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot alter type of a column used by a publication WHERE clause ({} depends on \
             column \"{}\")",
            crate::ddl::depend::describe(interp, publication),
            cmd.name
        )));
    }
    let dependent_views = views::find_views_depending_on_column(interp, relid, &cmd.name);
    if !dependent_views.is_empty() {
        // Match PG (SQLSTATE 0A000): any dependent view blocks `ALTER COLUMN
        // TYPE`, even when the change is binary-coercible. PG has no exemption
        // for "new type is the base of the old domain", so we don't either —
        // otherwise migrations the analyzer accepts would still fail at
        // production runtime.
        let view_names: Vec<String> = dependent_views
            .iter()
            .filter_map(|&v| {
                let c = interp.pg_class.get(&v)?;
                let nsname = interp.namespace_name(c.relnamespace)?;
                Some(QualifiedName::new(nsname, &c.relname).to_string())
            })
            .collect();
        let relname = interp
            .pg_class
            .get(&relid)
            .map(|c| c.relname.clone())
            .unwrap_or_default();
        return Err(DdlError::DependencyError(format!(
            "cannot alter type of a column used by a view or rule: column {relname}.{} \
             is referenced by view(s) {} (hint: drop the view(s) first, alter the column, \
             then recreate)",
            cmd.name,
            view_names.join(", "),
        )));
    }

    // The CHECK constraints and indexes reading the column are rebuilt
    // from the text ruleutils prints for them now.
    let field_dependents =
        crate::ddl::stored_exprs::deparse_for_rebuild(interp, relid, attr.attnum, &cmd.name);
    if let Some(attrs) = interp.pg_attribute.get_mut(&relid)
        && let Some(col) = attrs.iter_mut().find(|c| c.attname == cmd.name)
    {
        col.atttypid = new_type_oid;
        col.atttypmod = new_typmod;
        col.attcollation = new_collation;
    }
    // ATExecAlterColumnType: attstorage becomes the new type's, and the
    // compression method is reset.
    interp.attr_storage.remove(&(relid, attr.attnum));
    interp.attr_compression.remove(&(relid, attr.attnum));
    // The collation is the one the command names (or the type's default).
    interp.uncertain_collations.remove(&(relid, attr.attnum));
    // A rewrite of the rows gives every index a new relfilenode.
    if interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Table)
        && alter_type_rewrites(
            interp,
            &attr,
            new_type_oid,
            new_typmod,
            cd.raw_default.as_ref(),
        )
    {
        crate::ddl::indexes::table_rewritten(interp, relid);
        super::toast::heap_rewritten(interp, relid);
    }
    let retyped = Retyped {
        relid,
        attr,
        old_type: old_type_oid,
        field_dependents: std::rc::Rc::new(field_dependents),
    };
    let deferred = RETYPE_BATCH.with(|b| match b.borrow_mut().as_mut() {
        Some(batch) => {
            batch.push(retyped.clone());
            true
        }
        None => false,
    });
    if deferred {
        return Ok(());
    }
    rebuild_after_retype(interp, &retyped)
}

/// A column ALTER COLUMN TYPE changed: its relation, and the column as it
/// was.
#[derive(Clone)]
struct Retyped {
    relid: PgClassOid,
    attr: PgAttribute,
    old_type: crate::oid::PgTypeOid,
    /// Other relations' expressions selecting the column as a field.
    field_dependents: std::rc::Rc<crate::ddl::stored_exprs::FieldDependents>,
}

thread_local! {
    /// The columns the ALTER TABLE being applied has retyped so far, whose
    /// dependents are rebuilt once its ALTER TYPE subcommands are done.
    static RETYPE_BATCH: std::cell::RefCell<Option<Vec<Retyped>>> =
        const { std::cell::RefCell::new(None) };
}

/// ATPostAlterTypeCleanup for one retyped column: its indexes, foreign
/// keys and CHECK constraints rebuilt over the new type.
fn rebuild_after_retype(interp: &mut PgCatalog, r: &Retyped) -> Result<(), DdlError> {
    crate::ddl::indexes::rebuild_indexes_for_column_type(
        interp,
        r.relid,
        r.attr.attnum,
        r.old_type,
        r.attr.attcollation,
    )?;
    super::foreign_keys::repick_indexes_after_retype(interp, r.relid, r.attr.attnum);
    recheck_dependents_of_retyped_column(interp, r.relid, &r.attr)?;
    super::check_inherit::recook_checks_reading(interp, r.relid, r.attr.attnum);
    // ATExecAlterColumnType: the default (or generation expression) is
    // stored anew, coerced to the new type (StoreAttrDefault): its
    // dependencies are recorded anew.
    if let Some(super::check_inherit::StoredExpr::Written(expr)) = interp
        .attr_default_exprs
        .get(&(r.relid, r.attr.attnum))
        .cloned()
    {
        if r.attr.attgenerated.is_none() {
            crate::ddl::defaults::record_default_dependencies(
                interp,
                r.relid,
                r.attr.attnum,
                (*expr).as_ref(),
            );
        } else {
            crate::ddl::defaults::forget_default_dependencies(interp, r.relid, r.attr.attnum);
            crate::ddl::depend::record_column_expression(interp, r.relid, r.attr.attnum);
        }
    }
    crate::ddl::stored_exprs::rebuild_field_dependents(interp, &r.field_dependents)
}

/// The ALTER TYPE subcommands of one ALTER TABLE, run together as PG's
/// AT_PASS_ALTER_TYPE does: each dependent expression's text remembered
/// once, before any column of the statement changes
/// (RememberAllDependentForRebuilding), and the dependents rebuilt after
/// the last subcommand (ATPostAlterTypeCleanup). Dropped without
/// [`RetypeBatch::finish`] (a subcommand failed), it forgets the batch.
pub(crate) struct RetypeBatch(());

impl RetypeBatch {
    pub(crate) fn begin() -> Self {
        RETYPE_BATCH.with(|b| *b.borrow_mut() = Some(Vec::new()));
        crate::ddl::stored_exprs::begin_remembering();
        RetypeBatch(())
    }

    /// Rebuild what the batch's columns' dependents.
    pub(crate) fn finish(self, interp: &mut PgCatalog) -> Result<(), DdlError> {
        let retyped = RETYPE_BATCH
            .with(|b| b.borrow_mut().take())
            .unwrap_or_default();
        crate::ddl::stored_exprs::end_remembering();
        retyped
            .iter()
            .try_for_each(|r| rebuild_after_retype(interp, r))
    }
}

impl Drop for RetypeBatch {
    fn drop(&mut self) {
        RETYPE_BATCH.with(|b| *b.borrow_mut() = None);
        crate::ddl::stored_exprs::end_remembering();
    }
}

/// ATPostAlterTypeCleanup: what reads a retyped column is rebuilt from its
/// definition over the new type — partial indexes' predicates, then CHECK
/// constraints and foreign keys (both the referencing and the referenced
/// side) — and fails where the definition no longer fits (`operator does
/// not exist: text > integer`, a foreign key that "cannot be implemented").
/// `attr` is the column as it was.
fn recheck_dependents_of_retyped_column(
    interp: &PgCatalog,
    relid: PgClassOid,
    attr: &PgAttribute,
) -> Result<(), DdlError> {
    use crate::expr::{TypeGoal, infer_expr};
    use crate::pg_catalog::oid;
    let reads_column = |expr: Option<&typedpg_pg_query::ast::Node>| {
        expr.is_some_and(|inner| {
            inner.nodes().any(|(n, ..)| {
                matches!(n, typedpg_pg_query::NodeRef::ColumnRef(cr)
                    if cr.fields.last().and_then(|n| super::super::util::node_string(n.as_ref()))
                        == Some(attr.attname.as_str()))
            })
        })
    };
    let relname = relname_of(interp, relid);
    let nspname = interp
        .pg_class
        .get(&relid)
        .and_then(|c| interp.namespace_name(c.relnamespace))
        .unwrap_or("public")
        .to_owned();
    let attrs = interp.attributes_of(relid).to_vec();
    let mut scope = crate::scope::Scope::default();
    scope.add_dml_target(
        interp,
        &relname,
        QualifiedName::new(nspname, relname.clone()),
        &attrs,
    );
    let null_ctx = crate::nullability::NullabilityContext::default();
    let infer_bool = |expr: Option<&typedpg_pg_query::ast::Node>, clause: &str| {
        let mut params = crate::param_collector::ParamCollector::default();
        let found = infer_expr(
            expr,
            crate::expr::Ctx::new(&scope, &null_ctx, interp),
            &mut params,
            TypeGoal::NONE,
        )
        .and_then(|r| {
            r.check_unknown_value_coercion(
                oid::BOOL,
                crate::coerce::CoercionContext::Assignment,
                interp,
                expr,
            )?;
            Ok(r)
        })
        .map_err(|e| DdlError::UnsupportedDdl(e.to_string()))?;
        if !crate::coerce::coerces_to_boolean(found.type_oid, interp) {
            return Err(DdlError::UnsupportedDdl(format!(
                "argument of {clause} must be type boolean, not type {}",
                format_type_for_message(interp, found.type_oid)
            )));
        }
        Ok(())
    };

    // AT_PASS_OLD_INDEX: a primary key or unique constraint WITHOUT
    // OVERLAPS on the column is added again (transformIndexConstraint),
    // which needs a range or multirange type there.
    let new_type = interp
        .attributes_of(relid)
        .iter()
        .find(|a| a.attnum == attr.attnum)
        .map(|a| interp.unwrap_domain(a.atttypid));
    let range_like = new_type
        .and_then(|t| interp.pg_type.get(&t))
        .is_some_and(|t| matches!(t.typtype, TypType::Range | TypType::Multirange));
    if !range_like
        && interp.pg_constraint.values().any(|c| {
            c.conrelid == relid
                && c.conperiod
                && matches!(c.contype, ConType::PrimaryKey | ConType::Unique)
                && c.conkey.last() == Some(&attr.attnum)
        })
    {
        return Err(DdlError::Parse(format!(
            "column \"{}\" in WITHOUT OVERLAPS is not a range or multirange type",
            attr.attname
        )));
    }

    // AT_PASS_OLD_INDEX: the partial indexes' predicates.
    let mut indexes: Vec<&PgIndex> = interp
        .pg_index
        .values()
        .filter(|i| i.indrelid == relid)
        .collect();
    indexes.sort_by_key(|i| i.indexrelid);
    for index in indexes {
        if let Some(pred) = index.indpred.as_ref()
            && reads_column(pred.ast.as_ref())
        {
            infer_bool(
                crate::ddl::stored_exprs::over_own_row(interp, relid, pred.ast.as_ref()).as_ref(),
                "WHERE",
            )?;
        }
    }

    // AT_PASS_OLD_CONSTR: CHECK constraints reading the column, and the
    // foreign keys over it.
    let mut constraints: Vec<&PgConstraint> = interp
        .pg_constraint
        .values()
        .filter(|c| {
            (c.conrelid == relid && c.conkey.contains(&attr.attnum))
                || (c.contype == ConType::ForeignKey
                    && c.confrelid == Some(relid)
                    && c.confkey.contains(&attr.attnum))
        })
        .collect();
    constraints.sort_by_key(|c| c.oid);
    for con in constraints {
        match con.contype {
            ConType::Check => {
                if let Some(super::check_inherit::CheckDef {
                    expr: super::check_inherit::StoredExpr::Written(expr),
                    ..
                }) = interp.check_defs.get(&con.oid)
                {
                    infer_bool(
                        crate::ddl::stored_exprs::over_own_row(interp, relid, (**expr).as_ref())
                            .as_ref(),
                        "CHECK",
                    )?;
                }
            }
            ConType::ForeignKey => {
                let Some(target) = con.confrelid else {
                    continue;
                };
                let column = |rel: PgClassOid, attnum: i16| {
                    interp
                        .attributes_of(rel)
                        .iter()
                        .find(|a| a.attnum == attnum)
                        .cloned()
                };
                let keys = con.conkey.len().min(con.confkey.len());
                for (i, (&fk, &pk)) in con.conkey.iter().zip(&con.confkey).enumerate() {
                    let (Some(fk), Some(pk)) = (column(con.conrelid, fk), column(target, pk))
                    else {
                        continue;
                    };
                    if !super::foreign_keys::fk_types_compatible(
                        interp,
                        pk.atttypid,
                        fk.atttypid,
                        con.conperiod,
                        con.conperiod && i + 1 == keys,
                    ) {
                        return Err(DdlError::DependencyError(format!(
                            "foreign key constraint \"{}\" cannot be implemented (Key columns \
                             \"{}\" of the referencing table and \"{}\" of the referenced table \
                             are of incompatible types: {} and {}.)",
                            con.conname,
                            fk.attname,
                            pk.attname,
                            format_type_for_message(interp, fk.atttypid),
                            format_type_for_message(interp, pk.atttypid)
                        )));
                    }
                    let collation = |c: Option<crate::oid::PgCollationOid>| {
                        c.and_then(|c| interp.pg_collation.get(&c))
                    };
                    if let (Some(fkcoll), Some(pkcoll)) =
                        (collation(fk.attcollation), collation(pk.attcollation))
                        && fkcoll.oid != pkcoll.oid
                        && (!fkcoll.collisdeterministic || !pkcoll.collisdeterministic)
                    {
                        return Err(DdlError::DependencyError(format!(
                            "foreign key constraint \"{}\" cannot be implemented (Key columns \
                             \"{}\" of the referencing table and \"{}\" of the referenced table \
                             have incompatible collations: \"{}\" and \"{}\".  If either \
                             collation is nondeterministic, then both collations have to be the \
                             same.)",
                            con.conname, fk.attname, pk.attname, fkcoll.collname, pkcoll.collname
                        )));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// ATPrepAlterColumnType's transform of a USING expression. PG runs it in
/// the prep phase, for every subcommand, before any of them executes: the
/// expression reads the table as it was before the statement — a column
/// another subcommand drops is still there, and one it retypes still has
/// its old type. Called for each ALTER COLUMN TYPE before the passes run;
/// what PG refuses ahead of the transform (a missing, inherited, generated
/// or partition-key column, an unknown type, a relation storing no rows) is
/// left to `alter_column_type` to report.
pub(crate) fn prep_alter_column_using(
    interp: &PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
) -> Result<(), DdlError> {
    let Some(ast::Node::ColumnDef(cd)) = cmd.def.as_ref() else {
        return Ok(());
    };
    let (Some(_), Some(tn)) = (cd.raw_default.as_ref(), cd.type_name.as_ref()) else {
        return Ok(());
    };
    let using = &cd.raw_default;
    if !matches!(
        interp.pg_class.get(&relid).map(|c| c.relkind),
        Some(RelKind::Table | RelKind::Partitioned)
    ) {
        return Ok(());
    }
    // transformAlterTableStmt transforms USING before ATPrepAlterColumnType
    // looks at the column (that it exists, isn't inherited, ...): its
    // errors come first.
    transform_using(interp, relid, using.as_ref())?;
    let Some(attr) = interp.attribute_by_name(relid, &cmd.name).cloned() else {
        return Ok(());
    };
    if attr.attnum <= 0
        || attr.attgenerated.is_some()
        || attr.attinhcount > 0
        || in_partition_key(interp, relid, attr.attnum)
    {
        return Ok(());
    }
    let Ok(new_type_oid) = crate::ddl::functions::typename_type_id(interp, tn) else {
        return Ok(());
    };
    let Ok(new_typmod) = crate::typmod::encode(interp, new_type_oid, tn) else {
        return Ok(());
    };
    check_using_expression(
        interp,
        relid,
        &attr,
        using.as_ref(),
        new_type_oid,
        new_typmod,
    )
}

/// transformExpr of a USING expression in EXPR_KIND_ALTER_COL_TRANSFORM,
/// over the table's row.
fn transform_using(
    interp: &PgCatalog,
    relid: PgClassOid,
    expr: Option<&typedpg_pg_query::ast::Node>,
) -> Result<(), DdlError> {
    crate::ddl::expr_kind::check_expr_kind(
        interp,
        expr,
        crate::ddl::expr_kind::ExprKind::AlterColTransform,
    )?;
    let relname = relname_of(interp, relid);
    let nspname = interp
        .pg_class
        .get(&relid)
        .and_then(|c| interp.namespace_name(c.relnamespace))
        .unwrap_or("public")
        .to_owned();
    let attrs = interp.attributes_of(relid).to_vec();
    let mut scope = crate::scope::Scope::default();
    scope.add_dml_target(
        interp,
        &relname,
        QualifiedName::new(nspname, relname.clone()),
        &attrs,
    );
    let null_ctx = crate::nullability::NullabilityContext::default();
    let mut params = crate::param_collector::ParamCollector::default();
    crate::expr::infer_expr(
        expr,
        crate::expr::Ctx::new(&scope, &null_ctx, interp),
        &mut params,
        crate::expr::TypeGoal::NONE,
    )
    .map(|_| ())
    .map_err(|e| DdlError::UnsupportedDdl(format!("{e}")))
}

/// The USING expression of ALTER COLUMN TYPE: evaluated over the table's
/// row, its result must be assignment-coercible to the new type (an untyped
/// literal goes through the type's input).
fn check_using_expression(
    interp: &PgCatalog,
    relid: PgClassOid,
    attr: &PgAttribute,
    expr: Option<&typedpg_pg_query::ast::Node>,
    new_type: PgTypeOid,
    new_typmod: Option<i32>,
) -> Result<(), DdlError> {
    use crate::expr::{TypeGoal, infer_expr};
    use crate::nullability::NullabilityContext;
    use crate::param_collector::ParamCollector;
    use crate::scope::Scope;

    crate::ddl::expr_kind::check_expr_kind(
        interp,
        expr,
        crate::ddl::expr_kind::ExprKind::AlterColTransform,
    )?;
    let relname = relname_of(interp, relid);
    let nspname = interp
        .pg_class
        .get(&relid)
        .and_then(|c| interp.namespace_name(c.relnamespace))
        .unwrap_or("public")
        .to_owned();
    let attrs = interp.attributes_of(relid).to_vec();
    let mut scope = Scope::default();
    scope.add_dml_target(
        interp,
        &relname,
        QualifiedName::new(nspname, relname.clone()),
        &attrs,
    );
    let null_ctx = NullabilityContext::default();
    let mut params = ParamCollector::default();
    let wrap = |e: crate::error::AnalyzeError| DdlError::UnsupportedDdl(format!("{e}"));
    let result = infer_expr(
        expr,
        crate::expr::Ctx::new(&scope, &null_ctx, interp),
        &mut params,
        TypeGoal::NONE,
    )
    .map_err(wrap)?;
    if result.type_oid == crate::pg_catalog::oid::UNKNOWN {
        infer_expr(
            expr,
            crate::expr::Ctx::new(&scope, &null_ctx, interp),
            &mut params,
            TypeGoal::assignment(new_type),
        )
        .map_err(wrap)?;
        return Ok(());
    }
    if !crate::coerce::can_coerce(
        result.type_oid,
        new_type,
        crate::coerce::CoercionContext::Assignment,
        interp,
    ) {
        return Err(DdlError::Parse(format!(
            "result of USING clause for column \"{}\" cannot be cast automatically to type {}",
            attr.attname,
            format_type_for_message(interp, new_type)
        )));
    }
    // ATRewriteTable plans the expression, converted to the new type,
    // before it reads a row (`ExecPrepareExpr`): what the planner folds of
    // it fails the statement, rows or not.
    if interp
        .pg_class
        .get(&relid)
        .is_some_and(|c| c.relkind == crate::pg_catalog::RelKind::Table)
    {
        crate::expr::with_plan_time_checks(|| {
            infer_expr(
                expr,
                crate::expr::Ctx::new(&scope, &null_ctx, interp),
                &mut params,
                TypeGoal::NONE,
            )
            .map_err(wrap)?;
            match crate::typmod::assignment_error(interp, new_type, new_typmod, expr, None, || None)
            {
                Some(e) => Err(wrap(e)),
                None => Ok(()),
            }
        })?;
    }
    Ok(())
}

/// A type's default collation (`typcollation`): a domain's own, else its
/// base type's; `None` for non-collatable types.
pub(crate) fn type_collation(
    interp: &PgCatalog,
    type_oid: PgTypeOid,
) -> Option<crate::oid::PgCollationOid> {
    interp.pg_type.get(&type_oid).and_then(|t| t.typcollation)
}

/// BuildDescForRelation / ATExecAddColumn: a column holds one value.
pub(crate) fn check_not_setof(cd: &typedpg_pg_query::ast::ColumnDef) -> Result<(), DdlError> {
    if cd.type_name.as_ref().is_some_and(|tn| tn.setof) {
        return Err(DdlError::Parse(format!(
            "column \"{}\" cannot be declared SETOF",
            cd.colname
        )));
    }
    Ok(())
}

/// A column's collation (`GetColumnDefCollation`, parse_type.c): the
/// explicit `COLLATE` — which the type must support — or none, meaning the
/// type's default.
pub(crate) fn column_collation(
    interp: &PgCatalog,
    cd: &typedpg_pg_query::ast::ColumnDef,
    type_oid: PgTypeOid,
) -> Result<Option<crate::oid::PgCollationOid>, DdlError> {
    let Some(coll) = cd.coll_clause.as_deref() else {
        return Ok(None);
    };
    let resolved = crate::ddl::collations::collation_of_clause(interp, &coll.collname)?;
    let collatable = interp
        .pg_type
        .get(&interp.unwrap_domain(type_oid))
        .is_some_and(|t| t.typcollation.is_some());
    if !collatable && type_oid != crate::pg_catalog::oid::UNKNOWN {
        return Err(DdlError::Parse(format!(
            "collations are not supported by type {}",
            format_type_for_message(interp, type_oid)
        )));
    }
    Ok(Some(resolved))
}

/// The column `name` of `relid` for an ALTER COLUMN subcommand: PG's
/// `column "x" of relation "t" does not exist`, or `cannot alter system
/// column` for a system column.
fn alter_target_column(
    interp: &PgCatalog,
    relid: PgClassOid,
    name: &str,
) -> Result<PgAttribute, DdlError> {
    if let Some(attr) = interp.attribute_by_name(relid, name) {
        return Ok(attr.clone());
    }
    super::check_not_system_column(interp, relid, name)?;
    Err(DdlError::Parse(column_not_found_msg(interp, relid, name)))
}

fn not_generated_msg(interp: &PgCatalog, relid: PgClassOid, name: &str) -> String {
    format!(
        "column \"{name}\" of relation \"{}\" is not a generated column",
        relname_of(interp, relid)
    )
}

/// `ALTER COLUMN c DROP EXPRESSION [IF EXISTS]` (`ATPrepDropExpression` /
/// `ATExecDropExpression`): the column keeps its current values and becomes
/// an ordinary column without a default; the change reaches the children
/// too, and `ONLY` is refused while there are any. An inherited column
/// keeps its parent's expression, and a virtual column has no values to
/// keep.
pub(crate) fn drop_expression(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
) -> Result<(), DdlError> {
    let children = inherit::children_of(interp, relid);
    if !rec.recurse && !rec.recursing && !children.is_empty() {
        return Err(DdlError::UnsupportedDdl(
            "ALTER TABLE / DROP EXPRESSION must be applied to child tables too".into(),
        ));
    }
    if !rec.recursing {
        let attr = interp
            .attribute_by_name(relid, &cmd.name)
            .ok_or_else(|| DdlError::Parse(column_not_found_msg(interp, relid, &cmd.name)))?;
        if attr.attinhcount > 0 {
            return Err(DdlError::Parse(
                "cannot drop generation expression from inherited column".into(),
            ));
        }
    }
    let attr = alter_target_column(interp, relid, &cmd.name)?;
    let relname = relname_of(interp, relid);
    match attr.attgenerated {
        Some(AttGenerated::Virtual) => {
            return Err(DdlError::UnsupportedDdl(format!(
                "ALTER TABLE / DROP EXPRESSION is not supported for virtual generated columns \
                 (Column \"{}\" of relation \"{relname}\" is a virtual generated column.)",
                cmd.name
            )));
        }
        None if cmd.missing_ok => {}
        None => return Err(DdlError::Parse(not_generated_msg(interp, relid, &cmd.name))),
        Some(AttGenerated::Stored) => {
            if let Some(attrs) = interp.pg_attribute.get_mut(&relid)
                && let Some(a) = attrs.iter_mut().find(|a| a.attnum == attr.attnum)
            {
                a.attgenerated = None;
                a.atthasdef = false;
            }
            interp.attr_default_types.remove(&(relid, attr.attnum));
            interp.attr_default_exprs.remove(&(relid, attr.attnum));
            interp.generated_refs.remove(&(relid, attr.attnum));
        }
    }
    if rec.recurse {
        for child in children {
            if interp.attribute_by_name(child, &cmd.name).is_some() {
                drop_expression(interp, child, cmd, rec.child())?;
            }
        }
    }
    Ok(())
}

/// `ALTER COLUMN c SET EXPRESSION AS (expr)` (`ATExecSetExpression`): only
/// for a generated column, and — until PG rechecks the constraints and row
/// filters over the new values — not for a virtual one of a table with CHECK
/// constraints or in a publication. The new expression is cooked like the
/// original one (`cookDefault`); the change reaches the children.
pub(crate) fn set_expression(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
) -> Result<(), DdlError> {
    let attr = alter_target_column(interp, relid, &cmd.name)?;
    let Some(kind) = attr.attgenerated else {
        return Err(DdlError::Parse(not_generated_msg(interp, relid, &cmd.name)));
    };
    let relname = relname_of(interp, relid);
    let virtual_detail = || {
        format!(
            "(Column \"{}\" of relation \"{relname}\" is a virtual generated column.)",
            cmd.name
        )
    };
    // PostgreSQL 19 lifted the restriction for tables with CHECK
    // constraints: they are rebuilt with the column.
    if kind == AttGenerated::Virtual
        && crate::ddl::publications::relation_in_publication(interp, relid)
    {
        return Err(DdlError::UnsupportedDdl(format!(
            "ALTER TABLE / SET EXPRESSION is not supported for virtual generated columns in \
             tables that are part of a publication {}",
            virtual_detail()
        )));
    }
    if kind == AttGenerated::Stored
        && interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Table)
        && let Some(row_type) = interp.pg_class.get(&relid).and_then(|c| c.reltype)
    {
        find_composite_type_dependencies(interp, row_type, relid)?;
    }
    if cmd.def.is_some() {
        let cooked = super::generated::cook_generation_expr(
            interp,
            relid,
            &attr.attname,
            attr.atttypid,
            kind,
            cmd.def.as_ref(),
        )?;
        cooked.record(interp, relid, attr.attnum);
    }
    // A stored column is computed anew: the rows are rewritten.
    if kind == AttGenerated::Stored {
        crate::ddl::indexes::table_rewritten(interp, relid);
        super::toast::heap_rewritten(interp, relid);
    }
    if rec.recurse {
        for child in inherit::children_of(interp, relid) {
            if interp.attribute_by_name(child, &cmd.name).is_some() {
                set_expression(interp, child, cmd, rec.child())?;
            }
        }
    }
    Ok(())
}
