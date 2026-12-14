//! Extended statistics (`CREATE / ALTER / DROP STATISTICS`). They don't
//! affect typing, but PG validates their definition (`CreateStatistics`)
//! and keeps their names unique per schema, and a statistics object goes
//! away with its table or any column it reads.

use typedpg_pg_query::ast::{self, AlterStatsStmt, CreateStatsStmt};

use super::DdlError;
use super::util::node_string;
use crate::oid::{PgClassOid, PgNamespaceOid};
use crate::pg_catalog::{PgCatalog, RelKind, SYSTEM_COLUMNS};

/// `pg_statistic_ext`: a statistics object on one relation.
#[derive(Clone, Debug)]
pub(crate) struct StatisticsObject {
    pub(crate) name: String,
    pub(crate) namespace: PgNamespaceOid,
    pub(crate) relid: PgClassOid,
    pub(crate) oid: crate::oid::PgGenericOid,
    /// The columns it reads (`stxkeys` and the expressions' columns).
    pub(crate) attnums: Vec<i16>,
    /// `stxkeys`: its plain columns, in attnum order (read by the catalog
    /// oracle and by `LIKE … INCLUDING STATISTICS`).
    pub(crate) keys: Vec<i16>,
    /// `stxkind`: the kinds it builds (`d`, `f`, `m`, `e`).
    pub(crate) kinds: Vec<char>,
    /// How many expressions it has (`stxexprs`).
    #[cfg(feature = "pg_sanity")]
    pub(crate) exprs: usize,
    /// The expressions, as written (a virtual generated column's is its
    /// column reference).
    pub(crate) expressions: Vec<super::tables::check_inherit::StoredExpr>,
}

/// STATS_MAX_DIMENSIONS.
const MAX_DIMENSIONS: usize = 8;

fn split(names: &[Option<typedpg_pg_query::ast::Node>]) -> (Option<String>, String) {
    let parts: Vec<&str> = names
        .iter()
        .filter_map(|n| node_string(n.as_ref()))
        .collect();
    match parts.as_slice() {
        [schema, name] => (Some((*schema).to_owned()), (*name).to_owned()),
        [.., name] => (None, (*name).to_owned()),
        [] => (None, String::new()),
    }
}

/// get_statistics_object_oid: an unqualified name is looked up along the
/// search path.
fn find(interp: &PgCatalog, names: &[Option<typedpg_pg_query::ast::Node>]) -> Option<usize> {
    let (schema, name) = split(names);
    interp
        .schemas_for_lookup(schema.as_deref())
        .into_iter()
        .find_map(|ns| {
            interp
                .statistics
                .iter()
                .position(|s| s.namespace == ns && s.name == name)
        })
}

/// get_statistics_object_oid's error: a schema that doesn't exist first.
pub(crate) fn not_found(
    interp: &PgCatalog,
    names: &[Option<typedpg_pg_query::ast::Node>],
) -> DdlError {
    let parts: Vec<&str> = names
        .iter()
        .filter_map(|n| node_string(n.as_ref()))
        .collect();
    if let [schema, _] = parts.as_slice()
        && interp.namespace_oid(schema).is_none()
    {
        return DdlError::TableNotFound(super::schema_not_exist_message(schema));
    }
    DdlError::TypeNotFound(format!(
        "statistics object \"{}\" does not exist",
        parts.join(".")
    ))
}

pub fn create_statistics(interp: &mut PgCatalog, stmt: &CreateStatsStmt) -> Result<(), DdlError> {
    // ProcessUtilitySlow.
    if stmt.relations.len() != 1 {
        return Err(DdlError::UnsupportedDdl(
            "only a single relation is allowed in CREATE STATISTICS".into(),
        ));
    }
    let Some(ast::Node::RangeVar(rv)) = stmt.relations[0].as_ref() else {
        return Err(DdlError::UnsupportedDdl(
            "CREATE STATISTICS only supports relation names in the FROM clause".into(),
        ));
    };
    let (_, relid) = super::util::lookup_relation(interp, rv)?;
    let class = interp.pg_class.get(&relid).cloned();
    let kinds = match class.as_ref().map(|c| c.relkind) {
        Some(
            RelKind::Table
            | RelKind::Partitioned
            | RelKind::ForeignTable
            | RelKind::MaterializedView,
        ) => None,
        Some(kind) => Some(kind.plural()),
        None => Some("this relation"),
    };
    if let Some(kinds) = kinds {
        return Err(DdlError::Parse(format!(
            "cannot define statistics for relation \"{}\" (This operation is not supported \
             for {kinds}.)",
            rv.relname
        )));
    }
    // CreateStatistics: not on a system catalog.
    super::util::check_not_system_class(interp, relid)?;
    let Some(class) = class else {
        return Ok(());
    };

    // The name: explicit, or ChooseExtendedStatisticName in the table's
    // schema.
    let explicit = (!stmt.defnames.is_empty()).then(|| split(&stmt.defnames));
    let namespace = match explicit.as_ref().and_then(|(s, _)| s.as_deref()) {
        Some(schema) => interp
            .namespace_oid(schema)
            .ok_or_else(|| DdlError::TableNotFound(super::schema_not_exist_message(schema)))?,
        None if explicit.is_some() => {
            let schema = super::util::creation_schema(interp)?;
            interp.namespace_oid(&schema).unwrap_or(class.relnamespace)
        }
        None => class.relnamespace,
    };
    if let Some((_, name)) = explicit.as_ref()
        && interp
            .statistics
            .iter()
            .any(|s| s.namespace == namespace && &s.name == name)
    {
        if stmt.if_not_exists {
            return Ok(());
        }
        return Err(DdlError::DuplicateObject(format!(
            "statistics object \"{name}\" already exists"
        )));
    }

    // The columns and expressions (CreateStatistics, PostgreSQL 19).
    let numcols = stmt.exprs.len();
    if numcols > MAX_DIMENSIONS {
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot have more than {MAX_DIMENSIONS} columns in statistics"
        )));
    }
    let system_column = || {
        DdlError::UnsupportedDdl("statistics creation on system columns is not supported".into())
    };
    let mut columns: Vec<i16> = Vec::new();
    let mut exprs: Vec<super::tables::check_inherit::StoredExpr> = Vec::new();
    let mut attnums: Vec<i16> = Vec::new();
    let mut name_parts: Vec<String> = Vec::new();
    let no_btree_opclass = |name: &str, typ| {
        DdlError::UnsupportedDdl(format!(
            "cannot create multivariate statistics on column \"{name}\" (The type {} has no \
             default btree operator class.)",
            super::util::format_type_for_message(interp, typ)
        ))
    };
    // The expressions and the types they produce (find_composite_type_
    // dependencies' view of them).
    let mut raw_exprs: Vec<Option<&typedpg_pg_query::ast::Node>> = Vec::new();
    let mut expr_results: Vec<crate::oid::PgTypeOid> = Vec::new();
    for elem in &stmt.exprs {
        let Some(ast::Node::StatsElem(se)) = elem.as_ref() else {
            continue;
        };
        // A column, by name or in parentheses (a Var): CreateStatistics
        // treats `(a)` as the column `a`.
        let column = if !se.name.is_empty() {
            Some(se.name.as_str())
        } else {
            parenthesized_column(interp, relid, se.expr.as_ref())
        };
        if let Some(column) = column {
            if SYSTEM_COLUMNS.iter().any(|(n, ..)| *n == column) {
                return Err(system_column());
            }
            let Some(attr) = interp.attribute_by_name(relid, column).cloned() else {
                if se.name.is_empty() {
                    // A whole-row Var, `(t)`: varattno 0.
                    return Err(system_column());
                }
                return Err(DdlError::Parse(format!(
                    "column \"{column}\" does not exist"
                )));
            };
            // lookup_type_cache(TYPECACHE_LT_OPR): the `<` of the type's
            // default btree operator class, element- / field-wise for an
            // array or a composite — for multivariate statistics only.
            if numcols > 1 && !crate::clause::has_ordering_operator(interp, attr.atttypid) {
                return Err(no_btree_opclass(&attr.attname, attr.atttypid));
            }
            attnums.push(attr.attnum);
            if attr.attgenerated == Some(crate::pg_catalog::AttGenerated::Virtual) {
                // A virtual generated column is treated as an expression
                // (its Var).
                let var = ast::Node::ColumnRef(typedpg_pg_query::NodeBox::new(
                    typedpg_pg_query::ast::ColumnRef {
                        fields: vec![Some(ast::Node::String(typedpg_pg_query::NodeBox::new(
                            typedpg_pg_query::ast::String {
                                sval: attr.attname.clone(),
                            },
                        )))],
                        location: -1,
                    },
                ));
                exprs.push(super::tables::check_inherit::StoredExpr::written(Some(
                    &var,
                )));
            } else {
                columns.push(attr.attnum);
            }
            name_parts.push(if se.name.is_empty() {
                "expr".into()
            } else {
                se.name.clone()
            });
        } else if se.expr.is_some() {
            let expr = &se.expr;
            let typ = match super::volatile::infer_over_relation(interp, relid, expr.as_ref(), None)
            {
                Some(Err(e)) => return Err(DdlError::UnsupportedDdl(e.to_string())),
                Some(Ok(t)) => Some(t),
                None => None,
            };
            if let Some(inner) = expr.as_ref() {
                let nodes: Vec<_> = inner.nodes().collect();
                // A field selection on the whole row, `(t).a`, is the
                // column `a` (transformIndirection), not the whole row.
                let selections: Vec<_> = nodes
                    .iter()
                    .filter_map(|(n, ..)| match n {
                        typedpg_pg_query::NodeRef::AIndirection(ind) => {
                            whole_row_field(interp, relid, ind)
                        }
                        _ => None,
                    })
                    .collect();
                for (n, ..) in nodes {
                    let col = match n {
                        typedpg_pg_query::NodeRef::ColumnRef(cr)
                            if !selections.iter().any(|(r, _)| std::ptr::eq(*r, cr)) =>
                        {
                            cr.fields
                                .last()
                                .and_then(|n| node_string(n.as_ref()))
                                .map(|c| (c, cr.fields.len() == 1))
                        }
                        typedpg_pg_query::NodeRef::AIndirection(ind) => {
                            whole_row_field(interp, relid, ind).map(|(_, f)| (f, false))
                        }
                        _ => None,
                    };
                    if let Some((col, bare)) = col {
                        // pull_varattnos: no system column (nor the
                        // whole row).
                        if let Some(a) = interp.attribute_by_name(relid, col) {
                            attnums.push(a.attnum);
                        } else if SYSTEM_COLUMNS.iter().any(|(n, ..)| *n == col)
                            || (bare && col == class.relname)
                        {
                            return Err(system_column());
                        }
                    }
                }
            }
            // CheckAttributeType (PostgreSQL 18.7): a type that can be
            // stored, as a column's — not a pseudo-type (an anonymous
            // record's typmod is valid only in the session that built it).
            if let Some(t) = typ.as_ref()
                && (t.type_oid != crate::pg_catalog::oid::UNKNOWN
                    || super::indexes::certainly_unknown(expr.as_ref(), t))
            {
                super::tables::check_expression_type(interp, t.type_oid)?;
                // ... and, of a collatable type, with a collation.
                if t.no_collation.is_some()
                    && interp
                        .pg_type
                        .get(&t.type_oid)
                        .is_some_and(|ty| ty.typcollation.is_some())
                {
                    return Err(DdlError::Parse(format!(
                        "no collation was derived for expression with collatable type {} (Use \
                         the COLLATE clause to set the collation explicitly.)",
                        super::util::format_type_for_message(interp, t.type_oid)
                    )));
                }
            }
            // A type without `<` — but only when there are several
            // columns: a single expression gets the regular statistics.
            if numcols > 1
                && let Some(t) = typ.as_ref()
                && (super::indexes::certainly_unknown(expr.as_ref(), t)
                    || (t.type_oid != crate::pg_catalog::oid::UNKNOWN
                        && !crate::clause::has_ordering_operator(interp, t.type_oid)))
            {
                return Err(DdlError::UnsupportedDdl(format!(
                    "cannot create multivariate statistics on this expression (The type {} has \
                     no default btree operator class.)",
                    super::util::format_type_for_message(interp, t.type_oid)
                )));
            }
            exprs.push(super::tables::check_inherit::StoredExpr::written(
                expr.as_ref(),
            ));
            raw_exprs.push(expr.as_ref());
            expr_results.extend(
                typ.as_ref()
                    .map(|t| t.type_oid)
                    .filter(|t| *t != crate::pg_catalog::oid::UNKNOWN),
            );
            name_parts.push("expr".into());
        }
    }
    // At least two columns, or a single expression (or virtual generated
    // column).
    if numcols < 2 && exprs.len() != 1 {
        return Err(DdlError::Parse(
            "cannot create extended statistics on a single non-virtual column (Univariate \
             statistics are already built for each individual non-virtual table column.)"
                .into(),
        ));
    }
    if numcols == 1 && !stmt.stat_types.is_empty() {
        return Err(DdlError::UnsupportedDdl(
            "cannot specify statistics kinds when building univariate statistics".into(),
        ));
    }
    // Statistic kinds.
    for kind in stmt
        .stat_types
        .iter()
        .filter_map(|n| node_string(n.as_ref()))
    {
        if !matches!(kind, "ndistinct" | "dependencies" | "mcv") {
            return Err(DdlError::Parse(format!(
                "unrecognized statistics kind \"{kind}\""
            )));
        }
    }
    let mut sorted = columns.clone();
    sorted.sort_unstable();
    if sorted.windows(2).any(|w| w[0] == w[1]) {
        return Err(DdlError::DuplicateObject(
            "duplicate column name in statistics definition".into(),
        ));
    }
    // CreateStatistics compares the transformed expressions (`equal()`).
    if exprs.iter().enumerate().any(|(i, e)| {
        exprs[..i].iter().any(|prev| {
            super::tables::check_inherit::same_stored(interp, (relid, prev), (relid, e), None)
        })
    }) {
        return Err(DdlError::DuplicateObject(
            "duplicate expression in statistics definition".into(),
        ));
    }

    let name = match explicit {
        Some((_, name)) => name,
        None => choose_name(interp, namespace, &class.relname, &name_parts),
    };
    attnums.sort_unstable();
    attnums.dedup();
    let oid = crate::oid::PgGenericOid::from_nonzero(interp.alloc_oid()?);
    let refs: Vec<super::depend::Reference> = raw_exprs
        .iter()
        .flat_map(|e| super::depend::expression_references(interp, *e, Some(relid)))
        .collect();
    let refers = super::depend::type_references(&refs);
    super::depend::note_expr_type_use(
        interp,
        super::depend::ObjectAddress {
            classid: super::depend::PG_STATISTIC_EXT_RELID,
            objid: oid,
            objsubid: 0,
        },
        super::depend::ExprTypeUse {
            refers,
            results: expr_results.clone(),
        },
    );
    // CreateStatistics: the kinds named, or all of them for several
    // columns — and the expressions' statistics when there are some.
    let (keys, kinds) = {
        let named: Vec<&str> = stmt
            .stat_types
            .iter()
            .filter_map(|n| node_string(n.as_ref()))
            .collect();
        let mut kinds: Vec<char> = Vec::new();
        if numcols > 1 {
            for (kind, c) in [("ndistinct", 'd'), ("dependencies", 'f'), ("mcv", 'm')] {
                if named.is_empty() || named.contains(&kind) {
                    kinds.push(c);
                }
            }
        }
        if !exprs.is_empty() {
            kinds.push('e');
        }
        let mut keys = columns.clone();
        keys.sort_unstable();
        (keys, kinds)
    };
    interp.statistics.push(StatisticsObject {
        name: name.clone(),
        namespace,
        relid,
        oid,
        attnums,
        keys,
        kinds,
        #[cfg(feature = "pg_sanity")]
        exprs: exprs.len(),
        expressions: exprs.clone(),
    });
    // recordDependencyOnSingleRelExpr: what the expressions refer to
    // beyond the table (whose columns are dropped with the statistics,
    // drop_column_statistics), and the types they produce (PostgreSQL
    // 18.7).
    let mut outside: Vec<super::depend::Reference> = refs
        .into_iter()
        .filter(|r| match r {
            super::depend::Reference::Column(rel, _) => *rel != relid,
            super::depend::Reference::Object(a) => {
                !(a.classid == crate::pg_catalog::PG_CLASS_RELID && a.objid.get() == relid.get())
            }
            super::depend::Reference::Named(_) => true,
        })
        .collect();
    outside.extend(
        expr_results
            .iter()
            .map(|t| super::depend::Reference::Object(super::depend::ObjectAddress::type_(*t))),
    );
    super::depend::record_named(
        interp,
        super::depend::NamedObject::Statistics { name, namespace },
        &outside,
    )
}

/// `LIKE source INCLUDING STATISTICS` (expandTableLikeClause →
/// generateClonedExtStatsStmt): each statistics object of `source`, in OID
/// order, is created again on `relid` by an unnamed `CREATE STATISTICS` —
/// its plain columns by name (`stxkeys` order), then its expressions, with
/// its kinds but the expressions' one — so it is named
/// `<table>_<columns>_stat` (an expression's part is `expr`, a taken name
/// gets a number) and depends on the copy's columns.
pub(crate) fn clone_for_like(
    interp: &mut PgCatalog,
    source: PgClassOid,
    relid: PgClassOid,
) -> Result<(), DdlError> {
    use typedpg_pg_query::NodeBox;
    let Some(class) = interp.pg_class.get(&relid) else {
        return Ok(());
    };
    let relname = class.relname.clone();
    let relation = ast::Node::RangeVar(NodeBox::new(ast::RangeVar {
        schemaname: interp
            .namespace_name(class.relnamespace)
            .unwrap_or_default()
            .to_owned(),
        relname: class.relname.clone(),
        inh: true,
        relpersistence: "p".into(),
        location: -1,
        ..Default::default()
    }));
    let mut objects: Vec<StatisticsObject> = interp
        .statistics
        .iter()
        .filter(|s| s.relid == source)
        .cloned()
        .collect();
    objects.sort_by_key(|s| s.oid);
    let string = |s: &str| ast::Node::String(NodeBox::new(ast::String { sval: s.to_owned() }));
    for object in objects {
        let stat_types = object
            .kinds
            .iter()
            .filter_map(|k| match k {
                'd' => Some(string("ndistinct")),
                'f' => Some(string("dependencies")),
                'm' => Some(string("mcv")),
                _ => None,
            })
            .map(Some)
            .collect();
        let mut exprs: Vec<Option<ast::Node>> = Vec::new();
        for &attnum in &object.keys {
            let Some(attr) = interp
                .attributes_of(source)
                .iter()
                .find(|a| a.attnum == attnum)
            else {
                continue;
            };
            exprs.push(Some(ast::Node::StatsElem(NodeBox::new(ast::StatsElem {
                name: attr.attname.clone(),
                expr: None,
            }))));
        }
        for expr in &object.expressions {
            let super::tables::check_inherit::StoredExpr::Written(expr) = expr else {
                continue;
            };
            exprs.push(Some(ast::Node::StatsElem(NodeBox::new(ast::StatsElem {
                name: String::new(),
                expr: over_copy(interp, source, &relname, (**expr).as_ref()),
            }))));
        }
        create_statistics(
            interp,
            &CreateStatsStmt {
                stat_types,
                exprs,
                relations: vec![Some(relation.clone())],
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

/// A statistics expression of `source` over the row of its LIKE copy,
/// named `relname` (map_variable_attnos on PG's Vars): a column reference
/// loses the source's qualifiers, and the source's whole row, `(t).a`, is
/// the copy's.
fn over_copy(
    interp: &PgCatalog,
    source: PgClassOid,
    relname: &str,
    expr: Option<&ast::Node>,
) -> Option<ast::Node> {
    let source_name = interp.pg_class.get(&source)?.relname.clone();
    let mut tree = ast::ParseResult {
        version: 0,
        stmts: vec![ast::RawStmt {
            stmt: super::stored_exprs::over_own_row(interp, source, expr),
            stmt_location: 0,
            stmt_len: 0,
        }],
    };
    tree.for_each_node_mut(|n, _| {
        if let typedpg_pg_query::NodeMut::ColumnRef(cr) = n
            && let [Some(ast::Node::String(name))] = cr.fields.as_mut_slice()
            && name.sval == source_name
            && interp.attribute_by_name(source, &source_name).is_none()
        {
            name.sval = relname.to_owned();
        }
    });
    tree.stmts.pop().and_then(|s| s.stmt)
}

/// The column a statistics element `(…)` is when its expression is a bare
/// column reference to the table — a Var, which CreateStatistics takes as
/// the column: its name, or for a whole-row reference (`(t)`, attribute 0)
/// the table's.
fn parenthesized_column<'a>(
    interp: &PgCatalog,
    relid: PgClassOid,
    expr: Option<&'a typedpg_pg_query::ast::Node>,
) -> Option<&'a str> {
    let cr = match expr? {
        ast::Node::ColumnRef(cr) => cr,
        // `((t).a)`: the field selection is the Var of `a`.
        ast::Node::AIndirection(ind) if ind.indirection.len() == 1 => {
            return whole_row_field(interp, relid, ind)
                .map(|(_, f)| f)
                .filter(|f| {
                    interp.attribute_by_name(relid, f).is_some()
                        || SYSTEM_COLUMNS.iter().any(|(n, ..)| n == f)
                });
        }
        _ => return None,
    };
    let fields: Vec<&str> = cr
        .fields
        .iter()
        .map(|n| node_string(n.as_ref()))
        .collect::<Option<_>>()?;
    let (&last, qualifiers) = fields.split_last()?;
    if interp.attribute_by_name(relid, last).is_some()
        || SYSTEM_COLUMNS.iter().any(|(n, ..)| *n == last)
    {
        return Some(last);
    }
    // A single name that is no column is the table's row.
    let relname = interp.pg_class.get(&relid).map(|c| c.relname.as_str());
    (qualifiers.is_empty() && Some(last) == relname).then_some(last)
}

/// The field a selection on the table's whole row picks, `(t).a`, with the
/// whole-row reference it reads: transformIndirection turns it into that
/// column's Var (ParseComplexProjection's scanNSItemForColumn, which finds
/// system columns too). `t` must name no column of its own, or it is that
/// column.
fn whole_row_field<'a>(
    interp: &PgCatalog,
    relid: PgClassOid,
    ind: &'a typedpg_pg_query::ast::AIndirection,
) -> Option<(&'a typedpg_pg_query::ast::ColumnRef, &'a str)> {
    let field = node_string(ind.indirection.first()?.as_ref())?;
    let Some(ast::Node::ColumnRef(cr)) = ind.arg.as_ref() else {
        return None;
    };
    let [name] = cr.fields.as_slice() else {
        return None;
    };
    let name = node_string(name.as_ref())?;
    let relname = interp.pg_class.get(&relid).map(|c| c.relname.as_str());
    (Some(name) == relname && interp.attribute_by_name(relid, name).is_none())
        .then_some((cr, field))
}

/// ChooseExtendedStatisticName: `<table>_<columns>_stat`, numbered when
/// taken in the schema.
fn choose_name(
    interp: &PgCatalog,
    namespace: PgNamespaceOid,
    relname: &str,
    parts: &[String],
) -> String {
    // ChooseExtendedStatisticNameAddition: the names joined, not made
    // unique, cut at NAMEDATALEN.
    let mut addition = String::new();
    for part in parts {
        if !addition.is_empty() {
            addition.push('_');
        }
        addition.push_str(part);
        if addition.len() >= 64 {
            break;
        }
    }
    let base = super::util::make_object_name(relname, &addition, "stat");
    let mut candidate = base.clone();
    let mut n = 0;
    while interp
        .statistics
        .iter()
        .any(|s| s.namespace == namespace && s.name == candidate)
    {
        n += 1;
        let label = format!("stat{n}");
        candidate = super::util::make_object_name(relname, &addition, &label);
    }
    candidate
}

/// `ALTER STATISTICS [IF EXISTS] name SET STATISTICS n` (AlterStatistics).
pub fn alter_statistics(interp: &PgCatalog, stmt: &AlterStatsStmt) -> Result<(), DdlError> {
    if find(interp, &stmt.defnames).is_none() && !stmt.missing_ok {
        return Err(not_found(interp, &stmt.defnames));
    }
    Ok(())
}

/// `DROP STATISTICS [IF EXISTS] name`.
pub(crate) fn drop_statistics(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
) -> Result<(), DdlError> {
    let Some(ast::Node::List(l)) = obj_node else {
        return Ok(());
    };
    match find(interp, &l.items) {
        Some(i) => {
            interp.statistics.remove(i);
            Ok(())
        }
        None if missing_ok => Ok(()),
        None => Err(not_found(interp, &l.items)),
    }
}

/// `ALTER STATISTICS name RENAME TO new` (AlterObjectRename_internal).
pub(crate) fn rename_statistics(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::RenameStmt,
) -> Result<(), DdlError> {
    let Some(ast::Node::List(l)) = stmt.object.as_ref() else {
        return Ok(());
    };
    let Some(i) = find(interp, &l.items) else {
        if stmt.missing_ok {
            return Ok(());
        }
        return Err(not_found(interp, &l.items));
    };
    let namespace = interp.statistics[i].namespace;
    if interp
        .statistics
        .iter()
        .any(|s| s.namespace == namespace && s.name == stmt.newname)
    {
        let schema = interp.namespace_name(namespace).unwrap_or("?").to_owned();
        return Err(DdlError::DuplicateObject(format!(
            "statistics object \"{}\" already exists in schema \"{schema}\"",
            stmt.newname
        )));
    }
    interp.statistics[i].name = stmt.newname.clone();
    Ok(())
}

/// Whether a statistics object `names` exists (get_object_address).
pub(crate) fn statistics_exist(
    interp: &PgCatalog,
    names: &[Option<typedpg_pg_query::ast::Node>],
) -> bool {
    find(interp, names).is_some()
}

/// A dropped column takes the statistics objects reading it along.
pub(crate) fn drop_column_statistics(interp: &mut PgCatalog, relid: PgClassOid, attnum: i16) {
    interp
        .statistics
        .retain(|s| !(s.relid == relid && s.attnums.contains(&attnum)));
}

/// `ALTER STATISTICS name SET SCHEMA s` (AlterObjectNamespace_internal):
/// its name must be free in the new schema.
pub(crate) fn set_statistics_schema(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::AlterObjectSchemaStmt,
) -> Result<(), DdlError> {
    let Some(ast::Node::List(l)) = stmt.object.as_ref() else {
        return Ok(());
    };
    let Some(i) = find(interp, &l.items) else {
        if stmt.missing_ok {
            return Ok(());
        }
        return Err(not_found(interp, &l.items));
    };
    let old_ns = interp.statistics[i].namespace;
    let Some(new_ns) = super::util::set_schema_target(interp, old_ns, &stmt.newschema)? else {
        return Ok(());
    };
    let name = interp.statistics[i].name.clone();
    if interp
        .statistics
        .iter()
        .any(|s| s.namespace == new_ns && s.name == name)
    {
        return Err(DdlError::DuplicateObject(format!(
            "statistics object \"{name}\" already exists in schema \"{}\"",
            stmt.newschema
        )));
    }
    interp.statistics[i].namespace = new_ns;
    Ok(())
}
