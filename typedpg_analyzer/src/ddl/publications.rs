//! Publications (logical replication, publicationcmds.c): they don't
//! affect typing, but PG resolves the tables, columns, row filters and
//! schemas they name, validates their options and keeps membership.

use typedpg_pg_query::ast::{
    self, AlterPublicationAction, AlterPublicationStmt, CreatePublicationStmt,
    PublicationObjSpecType, PublicationTable,
};

use super::DdlError;
use crate::oid::{PgClassOid, PgNamespaceOid};
use crate::pg_catalog::{PgCatalog, RelKind, TypType};
use crate::qualified_name::QualifiedName;

/// A publication (`pg_publication`, `pg_publication_rel`,
/// `pg_publication_namespace`).
#[derive(Clone, Debug)]
pub(crate) struct Publication {
    pub(crate) name: String,
    tables: Vec<PubRel>,
    schemas: Vec<PgNamespaceOid>,
    /// `pubviaroot`.
    via_root: bool,
    /// `puballtables`: FOR ALL TABLES.
    all_tables: bool,
    /// `puballsequences`: FOR ALL SEQUENCES (PostgreSQL 19).
    all_sequences: bool,
    /// `pubinsert`, `pubupdate`, `pubdelete`, `pubtruncate`: the `publish`
    /// option.
    publish: [bool; 4],
    /// `pubgencols`: `n` (none) or `s` (stored).
    gencols: char,
}

/// A `pg_publication_rel` row: whether it has a row filter (`prqual`) and
/// a column list (`prattrs`).
#[derive(Clone, Copy, Debug)]
struct PubRel {
    /// `pg_publication_rel.oid`, once the table is added: the identity
    /// `pg_depend` rows name.
    pub(crate) oid: Option<crate::oid::PgGenericOid>,
    relid: PgClassOid,
    has_filter: bool,
    has_columns: bool,
    /// `prexcept` (PostgreSQL 19): a FOR ALL TABLES publication's EXCEPT
    /// entry, not a published table.
    except: bool,
}

enum Object<'a> {
    Table(PubRel, &'a PublicationTable),
    Schema(PgNamespaceOid),
}

fn missing(name: &str) -> DdlError {
    DdlError::TypeNotFound(format!("publication \"{name}\" does not exist"))
}

/// The options [`check_options`] parsed that membership rules depend on.
#[derive(Default)]
struct Options {
    via_root: Option<bool>,
    /// `publish`: insert, update, delete, truncate.
    publish: Option<[bool; 4]>,
    /// `publish_generated_columns`.
    gencols: Option<char>,
}

/// defGetBoolean (define.c): no value means true; otherwise 0 / 1 or,
/// case-insensitively, true / false / on / off.
fn def_get_boolean(name: &str, arg: Option<&ast::Node>) -> Result<bool, DdlError> {
    let value = match arg {
        None => return Ok(true),
        Some(ast::Node::Integer(i)) => match i.ival {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        },
        Some(ast::Node::Boolean(b)) => Some(b.boolval),
        Some(other) => match def_get_string(Some(other)).map(|s| s.to_ascii_lowercase()) {
            Some(s) if s == "true" || s == "on" => Some(true),
            Some(s) if s == "false" || s == "off" => Some(false),
            _ => None,
        },
    };
    value.ok_or_else(|| DdlError::Parse(format!("{name} requires a Boolean value")))
}

/// defGetString (define.c): an option value as text — a bare word such as
/// `off` arrives as a type name.
fn def_get_string(arg: Option<&ast::Node>) -> Option<String> {
    match arg? {
        ast::Node::String(s) => Some(s.sval.clone()),
        ast::Node::Integer(i) => Some(i.ival.to_string()),
        ast::Node::Float(f) => Some(f.fval.clone()),
        ast::Node::Boolean(b) => Some(b.boolval.to_string()),
        ast::Node::TypeName(tn) => Some(
            tn.names
                .iter()
                .filter_map(|n| super::util::node_string(n.as_ref()))
                .collect::<Vec<_>>()
                .join("."),
        ),
        _ => None,
    }
}

/// parse_publication_options.
fn check_options(options: &[Option<typedpg_pg_query::ast::Node>]) -> Result<Options, DdlError> {
    let mut out = Options::default();
    let mut seen: Vec<&str> = Vec::new();
    for opt in options {
        let Some(ast::Node::DefElem(de)) = opt.as_ref() else {
            continue;
        };
        // errorConflictingDefElem.
        if seen.contains(&de.defname.as_str()) {
            return Err(DdlError::Parse("conflicting or redundant options".into()));
        }
        seen.push(&de.defname);
        let arg = de.arg.as_ref();
        let value = def_get_string(arg);
        match de.defname.as_str() {
            "publish" => {
                let Some(value) = value else {
                    return Err(DdlError::Parse("publish requires a parameter".into()));
                };
                // SplitIdentifierString downcases the unquoted names.
                let mut publish = [false; 4];
                for part in value
                    .split(',')
                    .map(|p| p.trim().to_lowercase())
                    .filter(|p| !p.is_empty())
                {
                    let at = match part.as_str() {
                        "insert" => 0,
                        "update" => 1,
                        "delete" => 2,
                        "truncate" => 3,
                        _ => {
                            return Err(DdlError::Parse(format!(
                                "unrecognized value for publication option \"publish\": \"{part}\""
                            )));
                        }
                    };
                    publish[at] = true;
                }
                out.publish = Some(publish);
            }
            "publish_via_partition_root" => {
                out.via_root = Some(def_get_boolean(&de.defname, arg)?);
            }
            // defGetGeneratedColsOption.
            "publish_generated_columns" => {
                let value = value.unwrap_or_default();
                if value.eq_ignore_ascii_case("none") {
                    out.gencols = Some('n');
                } else if value.eq_ignore_ascii_case("stored") {
                    out.gencols = Some('s');
                } else {
                    return Err(DdlError::Parse(format!(
                        "invalid value for publication parameter \"publish_generated_columns\": \
                         \"{value}\" (Valid values are \"none\" and \"stored\".)"
                    )));
                }
            }
            other => {
                return Err(DdlError::Parse(format!(
                    "unrecognized publication parameter: \"{other}\""
                )));
            }
        }
    }
    Ok(out)
}

/// ObjectsInPublicationToOids + OpenTableList: resolve the objects, with
/// continuation entries taking the kind of the one before
/// (preprocess_pubobj_list). A table named twice is kept once, unless
/// either mention has a row filter or a column list; a table named without
/// ONLY brings its inheritance children along (not a partitioned table's
/// partitions), with its row filter and column list.
fn resolve_objects<'a>(
    interp: &PgCatalog,
    objects: &'a [Option<typedpg_pg_query::ast::Node>],
) -> Result<Vec<Object<'a>>, DdlError> {
    let mut out: Vec<Object<'a>> = Vec::new();
    let mut kind = PublicationObjSpecType::PublicationobjTable;
    for obj in objects {
        let Some(ast::Node::PublicationObjSpec(spec)) = obj.as_ref() else {
            continue;
        };
        let t = spec.pubobjtype;
        if t != PublicationObjSpecType::PublicationobjContinuation {
            kind = t;
        }
        match kind {
            PublicationObjSpecType::PublicationobjTable
            | PublicationObjSpecType::PublicationobjExceptTable => {
                let Some(pt) = spec.pubtable.as_deref() else {
                    continue;
                };
                let Some(rv) = pt.relation.as_ref() else {
                    continue;
                };
                // OpenTableList: table_openrv.
                let (_, relid) = super::util::lookup_table(interp, rv)?;
                let rel = PubRel {
                    oid: None,
                    relid,
                    has_filter: pt.where_clause.is_some(),
                    has_columns: !pt.columns.is_empty(),
                    except: kind == PublicationObjSpecType::PublicationobjExceptTable,
                };
                let earlier = |out: &[Object<'_>], relid: PgClassOid| {
                    out.iter().find_map(|o| match o {
                        Object::Table(r, _) if r.relid == relid => Some(*r),
                        _ => None,
                    })
                };
                let conflict = |what: &str, name: &str| {
                    DdlError::DuplicateObject(format!(
                        "conflicting or redundant {what} for table \"{name}\""
                    ))
                };
                if let Some(earlier) = earlier(&out, relid) {
                    if rel.has_filter || earlier.has_filter {
                        return Err(conflict("WHERE clauses", &relname(interp, relid)));
                    }
                    if rel.has_columns || earlier.has_columns {
                        return Err(conflict("column lists", &relname(interp, relid)));
                    }
                    continue;
                }
                out.push(Object::Table(rel, pt));
                if !rv.inh || is_partitioned(interp, relid) {
                    continue;
                }
                // The error names the relation opened last — the parent, or
                // the child added before (OpenTableList reuses `rel`).
                let mut opened = relid;
                for child in super::tables::inherit::all_inheritors(interp, relid) {
                    if let Some(earlier) = earlier(&out, child) {
                        if child != relid && (rel.has_filter || earlier.has_filter) {
                            return Err(conflict("WHERE clauses", &relname(interp, opened)));
                        }
                        if child != relid && (rel.has_columns || earlier.has_columns) {
                            return Err(conflict("column lists", &relname(interp, opened)));
                        }
                        continue;
                    }
                    opened = child;
                    out.push(Object::Table(
                        PubRel {
                            relid: child,
                            ..rel
                        },
                        pt,
                    ));
                }
            }
            PublicationObjSpecType::PublicationobjTablesInSchema => {
                let Some(ns) = interp.namespace_oid(&spec.name) else {
                    return Err(DdlError::TableNotFound(super::schema_not_exist_message(
                        &spec.name,
                    )));
                };
                out.push(Object::Schema(ns));
            }
            PublicationObjSpecType::PublicationobjTablesInCurSchema => {
                let schema = super::util::creation_schema(interp)?;
                if let Some(ns) = interp.namespace_oid(&schema) {
                    out.push(Object::Schema(ns));
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn relname(interp: &PgCatalog, relid: PgClassOid) -> String {
    interp
        .pg_class
        .get(&relid)
        .map(|c| c.relname.clone())
        .unwrap_or_default()
}

fn is_partitioned(interp: &PgCatalog, relid: PgClassOid) -> bool {
    interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Partitioned)
}

/// `relispartition`.
fn is_partition(interp: &PgCatalog, relid: PgClassOid) -> bool {
    interp
        .pg_inherits
        .iter()
        .any(|i| i.inhrelid == relid && is_partitioned(interp, i.inhparent))
}

/// The checks tables being added to publication `pubname` go through:
/// TransformPubWhereClauses, CheckPubRelationColumnList (`with_schemas`:
/// the publication has or gains FOR TABLES IN SCHEMA elements) and
/// PublicationAddTables' check_publication_add_relation /
/// pub_collist_validate.
fn check_tables_to_add(
    interp: &PgCatalog,
    pubname: &str,
    objects: &[Object<'_>],
    via_root: bool,
    with_schemas: bool,
) -> Result<(), DdlError> {
    let tables = || {
        objects.iter().filter_map(|o| match o {
            Object::Table(rel, pt) => Some((rel.relid, *pt)),
            Object::Schema(_) => None,
        })
    };
    for (relid, pt) in tables() {
        if pt.where_clause.is_none() {
            continue;
        }
        let filter = &pt.where_clause;
        if !via_root && is_partitioned(interp, relid) {
            return Err(DdlError::Parse(format!(
                "cannot use publication WHERE clause for relation \"{}\" (WHERE clause cannot be \
                 used for a partitioned table when publish_via_partition_root is false.)",
                relname(interp, relid)
            )));
        }
        check_row_filter(interp, relid, filter.as_ref())?;
    }
    for (relid, _) in tables().filter(|(_, pt)| !pt.columns.is_empty()) {
        let detail = if with_schemas {
            "Column lists cannot be specified in publications containing FOR TABLES IN SCHEMA \
             elements."
        } else if !via_root && is_partitioned(interp, relid) {
            "Column lists cannot be specified for partitioned tables when \
             publish_via_partition_root is false."
        } else {
            continue;
        };
        let Some(class) = interp.pg_class.get(&relid) else {
            continue;
        };
        let qn = QualifiedName::new(
            interp.namespace_name(class.relnamespace).unwrap_or("?"),
            class.relname.clone(),
        );
        return Err(DdlError::Parse(format!(
            "cannot use column list for relation \"{qn}\" in publication \"{pubname}\" ({detail})"
        )));
    }
    for object in objects {
        let Object::Table(rel, pt) = object else {
            continue;
        };
        let relid = rel.relid;
        // check_publication_add_relation: an EXCEPT entry is named with its
        // schema (unquoted, the message quotes the whole name), and must be
        // a root table.
        let cannot = if rel.except {
            let class = interp.pg_class.get(&relid);
            let name = format!(
                "{}.{}",
                class
                    .and_then(|c| interp.namespace_name(c.relnamespace))
                    .unwrap_or_default(),
                class.map(|c| c.relname.as_str()).unwrap_or_default()
            );
            format!("cannot specify relation \"{name}\" in the publication EXCEPT clause")
        } else {
            format!(
                "cannot add relation \"{}\" to publication",
                relname(interp, relid)
            )
        };
        if rel.except && is_partition(interp, relid) {
            return Err(DdlError::UnsupportedDdl(format!(
                "{cannot} (This operation is not supported for individual partitions.)"
            )));
        }
        let kinds = match interp.pg_class.get(&relid).map(|c| c.relkind) {
            Some(RelKind::Table | RelKind::Partitioned) => None,
            Some(RelKind::View) => Some("views"),
            Some(RelKind::MaterializedView) => Some("materialized views"),
            Some(RelKind::Sequence) => Some("sequences"),
            Some(RelKind::ForeignTable) => Some("foreign tables"),
            _ => Some("this relation"),
        };
        if let Some(kinds) = kinds {
            return Err(DdlError::UnsupportedDdl(format!(
                "{cannot} (This operation is not supported for {kinds}.)"
            )));
        }
        // Not a system table (IsCatalogRelation), nor a temporary or
        // unlogged one.
        let detail = if relid.get() < FIRST_UNPINNED_OBJECT_ID {
            Some("This operation is not supported for system tables.")
        } else {
            match interp.relpersistence.get(&relid) {
                Some('t') => Some("This operation is not supported for temporary tables."),
                Some('u') => Some("This operation is not supported for unlogged tables."),
                _ => None,
            }
        };
        if let Some(detail) = detail {
            return Err(DdlError::UnsupportedDdl(format!("{cannot} ({detail})")));
        }
        let relname = self::relname(interp, relid);
        // pub_collist_validate.
        let mut seen: Vec<&str> = Vec::new();
        for col in pt
            .columns
            .iter()
            .filter_map(|n| super::util::node_string(n.as_ref()))
        {
            if interp.attribute_by_name(relid, col).is_none() {
                if crate::pg_catalog::SYSTEM_COLUMNS
                    .iter()
                    .any(|(n, ..)| *n == col)
                {
                    return Err(DdlError::Parse(format!(
                        "cannot use system column \"{col}\" in publication column list"
                    )));
                }
                return Err(DdlError::Parse(format!(
                    "column \"{col}\" of relation \"{relname}\" does not exist"
                )));
            }
            if interp
                .attribute_by_name(relid, col)
                .and_then(|a| a.attgenerated)
                == Some(crate::pg_catalog::AttGenerated::Virtual)
            {
                return Err(DdlError::Parse(format!(
                    "cannot use virtual generated column \"{col}\" in publication column list"
                )));
            }
            if seen.contains(&col) {
                return Err(DdlError::DuplicateObject(format!(
                    "duplicate column \"{col}\" in publication column list"
                )));
            }
            seen.push(col);
        }
    }
    Ok(())
}

/// First OID of objects not created by initdb (`FirstNormalObjectId`).
const FIRST_NORMAL_OBJECT_ID: u32 = 16384;

/// `FirstUnpinnedObjectId`: below it, the system catalogs
/// (IsCatalogRelationOid).
const FIRST_UNPINNED_OBJECT_ID: u32 = 12000;

/// check_publication_add_schema: not a system schema nor a temporary one.
fn check_schemas_to_add(interp: &PgCatalog, objects: &[Object<'_>]) -> Result<(), DdlError> {
    for object in objects {
        let Object::Schema(ns) = object else {
            continue;
        };
        let detail = if interp.is_system_namespace(*ns) {
            "This operation is not supported for system schemas."
        } else if interp.temp_namespace == Some(*ns) {
            "Temporary schemas cannot be replicated."
        } else {
            continue;
        };
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot add schema \"{}\" to publication ({detail})",
            interp.namespace_name(*ns).unwrap_or_default()
        )));
    }
    Ok(())
}

/// CheckAlterPublication: a FOR ALL TABLES / ALL SEQUENCES publication
/// gains or loses no tables (its EXCEPT entries aside) or schemas, and only
/// one with neither switches to SET ALL TABLES / ALL SEQUENCES.
fn check_alter_publication(
    publication: &Publication,
    stmt: &AlterPublicationStmt,
    objects: &[Object<'_>],
) -> Result<(), DdlError> {
    let kind = match (publication.all_tables, publication.all_sequences) {
        (true, true) => Some("ALL TABLES, ALL SEQUENCES"),
        (true, false) => Some("ALL TABLES"),
        (false, true) => Some("ALL SEQUENCES"),
        (false, false) => None,
    };
    if let Some(kind) = kind {
        let detail = if objects.iter().any(|o| matches!(o, Object::Schema(_))) {
            "Schemas cannot be added to or dropped from"
        } else if objects
            .iter()
            .any(|o| matches!(o, Object::Table(rel, _) if !rel.except))
        {
            "Tables or sequences cannot be added to or dropped from"
        } else {
            ""
        };
        if !detail.is_empty() {
            return Err(DdlError::Parse(format!(
                "publication \"{}\" is defined as FOR {kind} ({detail} FOR {kind} \
                 publications.)",
                publication.name
            )));
        }
    }
    if (stmt.for_all_tables || stmt.for_all_sequences)
        && (publication.tables.iter().any(|t| !t.except) || !publication.schemas.is_empty())
    {
        return Err(DdlError::Parse(format!(
            "publication \"{}\" does not support {} operations (This operation requires the \
             publication to be defined as FOR ALL TABLES/SEQUENCES or to be empty.)",
            publication.name,
            if stmt.for_all_tables {
                "ALL TABLES"
            } else {
                "ALL SEQUENCES"
            }
        )));
    }
    Ok(())
}

/// TransformPubWhereClauses: the row filter is transformed as a WHERE
/// clause (`transformWhereClause` with EXPR_KIND_WHERE, coerced to
/// boolean) and then limited by `check_simple_rowfilter_expr`.
fn check_row_filter(
    interp: &PgCatalog,
    relid: PgClassOid,
    filter: Option<&typedpg_pg_query::ast::Node>,
) -> Result<(), DdlError> {
    let unsupported = |e: crate::error::AnalyzeError| DdlError::UnsupportedDdl(e.to_string());
    let used = std::cell::RefCell::new(Vec::new());
    let Some(result) = super::volatile::infer_over_relation(interp, relid, filter, Some(&used))
    else {
        return Ok(());
    };
    let result = result.map_err(unsupported)?;
    result
        .check_unknown_value_coercion(
            crate::pg_catalog::oid::BOOL,
            crate::coerce::CoercionContext::Assignment,
            interp,
            filter,
        )
        .map_err(unsupported)?;
    crate::clause::check_no_aggregates_or_windows(filter, interp, "WHERE").map_err(unsupported)?;
    crate::resolve::check_no_srf_in_clause(filter, interp, "WHERE").map_err(unsupported)?;
    // coerce_to_boolean.
    if !crate::coerce::coerces_to_boolean(result.type_oid, interp) {
        return Err(DdlError::UnsupportedDdl(format!(
            "argument of PUBLICATION WHERE must be type boolean, not type {}",
            super::util::format_type_for_message(interp, result.type_oid)
        )));
    }
    check_simple_rowfilter_expr(interp, relid, filter)?;
    // check_functions_in_node(contain_mutable_or_user_functions_checker)
    // over every function the filter runs, operators' included.
    let mutable = used.into_inner().into_iter().any(|oid| {
        oid.get() >= FIRST_NORMAL_OBJECT_ID
            || interp
                .pg_proc
                .get(&oid)
                .is_some_and(|p| p.provolatile != crate::pg_catalog::ProVolatile::Immutable)
    });
    if mutable {
        return Err(invalid_row_filter(
            "User-defined or built-in mutable functions are not allowed.",
        ));
    }
    Ok(())
}

fn invalid_row_filter(detail: &str) -> DdlError {
    DdlError::UnsupportedDdl(format!("invalid publication WHERE expression ({detail})"))
}

/// check_simple_rowfilter_expr_walker, over the raw expression: only the
/// node kinds that transform into the whitelisted executable nodes (Var,
/// Const, OpExpr, FuncExpr, BoolExpr, RelabelType, CollateExpr, CaseExpr,
/// ArrayExpr, RowExpr, CoalesceExpr, MinMaxExpr, XmlExpr, NullTest,
/// BooleanTest, ...), no system columns and no user-defined types. A cast
/// is allowed only when it becomes a cast function or a relabeling (not a
/// CoerceViaIO / ArrayCoerceExpr / CoerceToDomain).
fn check_simple_rowfilter_expr(
    interp: &PgCatalog,
    relid: PgClassOid,
    node: Option<&typedpg_pg_query::ast::Node>,
) -> Result<(), DdlError> {
    const ONLY_SIMPLE: &str = "Only columns, constants, built-in operators, built-in data types, \
                               built-in collations, and immutable built-in functions are allowed.";
    let Some(inner) = node else {
        return Ok(());
    };
    let type_of = |n: Option<&typedpg_pg_query::ast::Node>| {
        super::volatile::infer_over_relation(interp, relid, n, None)
            .and_then(Result::ok)
            .map(|t| t.type_oid)
    };
    let user_type =
        |t: Option<crate::oid::PgTypeOid>| t.is_some_and(|t| t.get() >= FIRST_NORMAL_OBJECT_ID);
    fn opt(n: Option<&typedpg_pg_query::ast::Node>) -> Vec<Option<&typedpg_pg_query::ast::Node>> {
        if n.is_some() { vec![n] } else { Vec::new() }
    }
    let children: Vec<Option<&typedpg_pg_query::ast::Node>> = match inner {
        ast::Node::ColumnRef(cr) => {
            let Some(name) = cr
                .fields
                .last()
                .and_then(|n| super::util::node_string(n.as_ref()))
            else {
                return Err(invalid_row_filter(ONLY_SIMPLE));
            };
            if interp.attribute_by_name(relid, name).is_none()
                && crate::pg_catalog::SYSTEM_COLUMNS
                    .iter()
                    .any(|(n, ..)| *n == name)
            {
                return Err(invalid_row_filter("System columns are not allowed."));
            }
            Vec::new()
        }
        ast::Node::AConst(_) => Vec::new(),
        ast::Node::TypeCast(tc) => {
            let arg = &tc.arg;
            let target = type_of(node);
            // The walker judges the node kind before its type: a cast to a
            // domain is a CoerceToDomain (a literal's too), which is not
            // allowed at all.
            if target
                .and_then(|t| interp.get_type(t))
                .is_some_and(|t| t.typtype == TypType::Domain)
            {
                return Err(invalid_row_filter(ONLY_SIMPLE));
            }
            // A cast literal folds into a Const, and a cast `ARRAY[…]`
            // constructor is built with the target type directly
            // (transformTypeCast) — neither leaves a coercion node.
            let literal = match arg.as_ref() {
                Some(ast::Node::AConst(_)) => true,
                Some(ast::Node::AArrayExpr(_)) => target
                    .and_then(|t| interp.get_type(t))
                    .is_some_and(|t| t.typcategory == crate::pg_catalog::TypCategory::Array),
                _ => false,
            };
            if !literal
                && let (Some(target), Some(source)) =
                    (target, arg.as_ref().and_then(|_| type_of(arg.as_ref())))
                && !matches!(
                    crate::coerce::coercion_pathway(
                        target,
                        source,
                        crate::coerce::CoercionContext::Explicit,
                        interp,
                    ),
                    Some(crate::coerce::CoercionPath::Func | crate::coerce::CoercionPath::Relabel)
                )
            {
                return Err(invalid_row_filter(ONLY_SIMPLE));
            }
            if user_type(target) {
                return Err(invalid_row_filter("User-defined types are not allowed."));
            }
            opt(arg.as_ref())
        }
        ast::Node::AExpr(e) => {
            let mut c: Vec<_> = opt(e.lexpr.as_ref());
            c.extend(opt(e.rexpr.as_ref()));
            c
        }
        ast::Node::List(l) => l.items.iter().map(Option::as_ref).collect(),
        ast::Node::BoolExpr(b) => b.args.iter().map(Option::as_ref).collect(),
        ast::Node::NullTest(t) => opt(t.arg.as_ref()),
        ast::Node::BooleanTest(t) => opt(t.arg.as_ref()),
        ast::Node::CaseExpr(c) => {
            let mut out: Vec<_> = opt(c.arg.as_ref());
            out.extend(c.args.iter().map(Option::as_ref));
            out.extend(opt(c.defresult.as_ref()));
            out
        }
        ast::Node::CaseWhen(w) => {
            let mut out: Vec<_> = opt(w.expr.as_ref());
            out.extend(opt(w.result.as_ref()));
            out
        }
        ast::Node::CoalesceExpr(c) => c.args.iter().map(Option::as_ref).collect(),
        ast::Node::MinMaxExpr(m) => m.args.iter().map(Option::as_ref).collect(),
        ast::Node::RowExpr(r) => r.args.iter().map(Option::as_ref).collect(),
        ast::Node::AArrayExpr(a) => a.elements.iter().map(Option::as_ref).collect(),
        ast::Node::XmlExpr(x) => x
            .named_args
            .iter()
            .chain(x.args.iter())
            .map(Option::as_ref)
            .collect(),
        ast::Node::CollateClause(c) => opt(c.arg.as_ref()),
        ast::Node::FuncCall(f) => f.args.iter().map(Option::as_ref).collect(),
        ast::Node::NamedArgExpr(n) => opt(n.arg.as_ref()),
        // ResTarget: an XMLELEMENT / XMLFOREST named argument.
        ast::Node::ResTarget(r) => opt(r.val.as_ref()),
        _ => return Err(invalid_row_filter(ONLY_SIMPLE)),
    };
    if matches!(
        inner,
        ast::Node::ColumnRef(_)
            | ast::Node::AExpr(_)
            | ast::Node::FuncCall(_)
            | ast::Node::CaseExpr(_)
            | ast::Node::CoalesceExpr(_)
            | ast::Node::MinMaxExpr(_)
    ) && user_type(type_of(node))
    {
        return Err(invalid_row_filter("User-defined types are not allowed."));
    }
    for child in children {
        check_simple_rowfilter_expr(interp, relid, child)?;
    }
    Ok(())
}

pub fn create_publication(
    interp: &mut PgCatalog,
    stmt: &CreatePublicationStmt,
) -> Result<(), DdlError> {
    if interp.publications.iter().any(|p| p.name == stmt.pubname) {
        return Err(DdlError::DuplicateObject(format!(
            "publication \"{}\" already exists",
            stmt.pubname
        )));
    }
    let options = check_options(&stmt.options)?;
    let via_root = options.via_root.unwrap_or(false);
    let objects = resolve_objects(interp, &stmt.pubobjects)?;
    // FOR ALL TABLES only adds its EXCEPT entries, FOR ALL SEQUENCES alone
    // nothing (the grammar gives neither anything else).
    if stmt.for_all_tables || !stmt.for_all_sequences {
        let with_schemas = objects.iter().any(|o| matches!(o, Object::Schema(_)));
        check_tables_to_add(interp, &stmt.pubname, &objects, via_root, with_schemas)?;
        check_schemas_to_add(interp, &objects)?;
    }
    let mut publication = Publication {
        name: stmt.pubname.clone(),
        tables: Vec::new(),
        schemas: Vec::new(),
        via_root,
        all_tables: stmt.for_all_tables,
        all_sequences: stmt.for_all_sequences,
        publish: options.publish.unwrap_or([true; 4]),
        gencols: options.gencols.unwrap_or('n'),
    };
    let mut tables = Vec::new();
    for object in objects {
        match object {
            Object::Table(rel, pt) => {
                publication.tables.push(rel);
                tables.push((rel.relid, pt));
            }
            Object::Schema(ns) => publication.schemas.push(ns),
        }
    }
    interp.publications.push(publication);
    register_tables(interp, &stmt.pubname, &tables)
}

/// publication_add_relation: each added table gets its
/// `pg_publication_rel` identity, which depends on the columns of its
/// column list and on what its row filter refers to.
fn register_tables(
    interp: &mut PgCatalog,
    pubname: &str,
    tables: &[(PgClassOid, &PublicationTable)],
) -> Result<(), DdlError> {
    for &(relid, pt) in tables {
        let oid = crate::oid::PgGenericOid::from_nonzero(interp.alloc_oid()?);
        if let Some(rel) = interp
            .publications
            .iter_mut()
            .find(|p| p.name == pubname)
            .and_then(|p| p.tables.iter_mut().find(|t| t.relid == relid))
        {
            rel.oid = Some(oid);
        }
        crate::ddl::depend::record_publication_rel(interp, pubname, relid, pt)?;
    }
    Ok(())
}

pub fn alter_publication(
    interp: &mut PgCatalog,
    stmt: &AlterPublicationStmt,
) -> Result<(), DdlError> {
    let Some(index) = interp
        .publications
        .iter()
        .position(|p| p.name == stmt.pubname)
    else {
        return Err(missing(&stmt.pubname));
    };
    let options = check_options(&stmt.options)?;
    // AlterPublicationOptions: a partitioned table's row filter or column
    // list needs publish_via_partition_root.
    if options.via_root == Some(false) {
        let publication = &interp.publications[index];
        for rel in &publication.tables {
            if !is_partitioned(interp, rel.relid) {
                continue;
            }
            let what = if rel.has_filter {
                "a WHERE clause"
            } else if rel.has_columns {
                "a column list"
            } else {
                continue;
            };
            return Err(DdlError::Parse(format!(
                "cannot set parameter \"publish_via_partition_root\" to false for publication \
                 \"{}\" (The publication contains {what} for partitioned table \"{}\", which is \
                 not allowed when \"publish_via_partition_root\" is false.)",
                stmt.pubname,
                relname(interp, rel.relid)
            )));
        }
    }
    if let Some(via_root) = options.via_root {
        interp.publications[index].via_root = via_root;
    }
    if let Some(publish) = options.publish {
        interp.publications[index].publish = publish;
    }
    if let Some(gencols) = options.gencols {
        interp.publications[index].gencols = gencols;
    }
    let action = stmt.action;
    let objects = resolve_objects(interp, &stmt.pubobjects)?;
    let adds_schemas = objects.iter().any(|o| matches!(o, Object::Schema(_)));
    let publication = &interp.publications[index];
    check_alter_publication(publication, stmt, &objects)?;
    let set_all = stmt.for_all_tables || stmt.for_all_sequences;
    match action {
        AlterPublicationAction::ApAddObjects => {
            let with_schemas = adds_schemas || !publication.schemas.is_empty();
            check_tables_to_add(
                interp,
                &stmt.pubname,
                &objects,
                publication.via_root,
                with_schemas,
            )?;
            check_schemas_to_add(interp, &objects)?;
        }
        AlterPublicationAction::ApSetObjects => {
            check_tables_to_add(
                interp,
                &stmt.pubname,
                &objects,
                publication.via_root,
                adds_schemas,
            )?;
            check_schemas_to_add(interp, &objects)?;
        }
        _ => {}
    }
    // The tables this command adds, registered once the publication has
    // them.
    let added: Vec<(PgClassOid, &PublicationTable)> = match action {
        AlterPublicationAction::ApAddObjects | AlterPublicationAction::ApSetObjects => objects
            .iter()
            .filter_map(|o| match o {
                Object::Table(rel, pt) => Some((rel.relid, *pt)),
                Object::Schema(_) => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let publication = &mut interp.publications[index];
    match action {
        AlterPublicationAction::ApAddObjects => {
            for object in &objects {
                if let Object::Table(rel, pt) = object {
                    if publication.tables.iter().any(|t| t.relid == rel.relid) {
                        let name = pt.relation.as_ref().map_or("", |rv| rv.relname.as_str());
                        return Err(DdlError::DuplicateObject(format!(
                            "relation \"{name}\" is already member of publication \"{}\"",
                            stmt.pubname
                        )));
                    }
                    publication.tables.push(*rel);
                }
            }
            // AlterPublicationSchemas.
            if adds_schemas && publication.tables.iter().any(|t| t.has_columns) {
                return Err(DdlError::Parse(format!(
                    "cannot add schema to publication \"{}\" (Schemas cannot be added if any \
                     tables that specify a column list are already part of the publication.)",
                    stmt.pubname
                )));
            }
            for object in objects {
                if let Object::Schema(ns) = object
                    && !publication.schemas.contains(&ns)
                {
                    publication.schemas.push(ns);
                }
            }
        }
        AlterPublicationAction::ApDropObjects => {
            for object in objects {
                match object {
                    // PublicationDropTables.
                    Object::Table(rel, pt) => {
                        if rel.has_columns {
                            return Err(DdlError::Parse(
                                "column list must not be specified in ALTER PUBLICATION ... DROP"
                                    .into(),
                            ));
                        }
                        if rel.has_filter {
                            return Err(DdlError::Parse(
                                "cannot use a WHERE clause when removing a table from a \
                                 publication"
                                    .into(),
                            ));
                        }
                        if !publication.tables.iter().any(|t| t.relid == rel.relid) {
                            let name = pt.relation.as_ref().map_or("", |rv| rv.relname.as_str());
                            return Err(DdlError::TypeNotFound(format!(
                                "relation \"{name}\" is not part of the publication"
                            )));
                        }
                        publication.tables.retain(|t| t.relid != rel.relid);
                    }
                    Object::Schema(ns) => publication.schemas.retain(|s| *s != ns),
                }
            }
        }
        AlterPublicationAction::ApSetObjects => {
            publication.tables.clear();
            publication.schemas.clear();
            for object in objects {
                match object {
                    Object::Table(rel, _) => publication.tables.push(rel),
                    Object::Schema(ns) => publication.schemas.push(ns),
                }
            }
            // AlterPublicationAllFlags.
            if set_all {
                publication.all_tables = stmt.for_all_tables;
                publication.all_sequences = stmt.for_all_sequences;
            }
        }
    }
    register_tables(interp, &stmt.pubname, &added)
}

/// GetRelationIncludedPublications (pg_publication.c): whether a
/// publication lists the table itself (`pg_publication_rel`, not an EXCEPT
/// entry).
pub(crate) fn relation_in_publication(interp: &PgCatalog, relid: PgClassOid) -> bool {
    interp
        .publications
        .iter()
        .any(|p| p.tables.iter().any(|t| t.relid == relid && !t.except))
}

/// RelationHasPublication (PostgreSQL 19): whether any publication lists
/// the table, published or in its EXCEPT clause.
pub(crate) fn relation_has_publication(interp: &PgCatalog, relid: PgClassOid) -> bool {
    interp
        .publications
        .iter()
        .any(|p| p.tables.iter().any(|t| t.relid == relid))
}

/// GetRelationExcludedPublications (PostgreSQL 19): the publications whose
/// EXCEPT clause names the table, in creation order.
pub(crate) fn publications_excluding(interp: &PgCatalog, relid: PgClassOid) -> Vec<String> {
    interp
        .publications
        .iter()
        .filter(|p| p.tables.iter().any(|t| t.relid == relid && t.except))
        .map(|p| p.name.clone())
        .collect()
}

/// DROP PUBLICATION [IF EXISTS] name.
pub(crate) fn drop_publication(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
) -> Result<(), DdlError> {
    let Some(name) = super::util::node_string(obj_node).map(str::to_owned) else {
        return Ok(());
    };
    let before = interp.publications.len();
    let rels: Vec<crate::oid::PgGenericOid> = interp
        .publications
        .iter()
        .filter(|p| p.name == name)
        .flat_map(|p| p.tables.iter().filter_map(|t| t.oid))
        .collect();
    interp.publications.retain(|p| p.name != name);
    for oid in rels {
        interp.remove_dependencies_of(super::depend::PG_PUBLICATION_REL_RELID, oid);
    }
    if interp.publications.len() == before && !missing_ok {
        return Err(missing(&name));
    }
    Ok(())
}

/// ALTER PUBLICATION name RENAME TO new.
pub(crate) fn rename_publication(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::RenameStmt,
) -> Result<(), DdlError> {
    let Some(old) = super::util::node_string(stmt.object.as_ref()) else {
        return Ok(());
    };
    let old = old.to_owned();
    if interp.publications.iter().any(|p| p.name == stmt.newname) {
        return Err(DdlError::DuplicateObject(format!(
            "publication \"{}\" already exists",
            stmt.newname
        )));
    }
    let Some(p) = interp.publications.iter_mut().find(|p| p.name == old) else {
        return Err(missing(&old));
    };
    p.name = stmt.newname.clone();
    Ok(())
}

/// Whether publication `name` exists.
pub(crate) fn publication_exists(interp: &PgCatalog, name: &str) -> bool {
    interp.publications.iter().any(|p| p.name == name)
}

/// `pg_publication.puballtables` of publication `name`, if it exists.
pub(crate) fn publication_all_tables(interp: &PgCatalog, name: &str) -> Option<bool> {
    interp
        .publications
        .iter()
        .find(|p| p.name == name)
        .map(|p| p.all_tables)
}

impl Publication {
    /// `puballtables`, `puballsequences`, `pubviaroot`, the `publish`
    /// flags and `pubgencols` (for the catalog oracle).
    #[cfg(feature = "pg_sanity")]
    pub(crate) fn flags(&self) -> (bool, bool, bool, [bool; 4], char) {
        (
            self.all_tables,
            self.all_sequences,
            self.via_root,
            self.publish,
            self.gencols,
        )
    }

    /// Each `pg_publication_rel` row's table, whether it has a row filter
    /// and a column list, and `prexcept` (for the catalog oracle).
    #[cfg(feature = "pg_sanity")]
    pub(crate) fn relation_rows(&self) -> Vec<(PgClassOid, bool, bool, bool)> {
        self.tables
            .iter()
            .map(|t| (t.relid, t.has_filter, t.has_columns, t.except))
            .collect()
    }

    /// The `pg_publication_rel` rows (table, `prexcept`) and the
    /// `pg_publication_namespace` rows' schemas (for the catalog oracle).
    #[cfg(feature = "pg_sanity")]
    pub(crate) fn members(&self) -> (Vec<(PgClassOid, bool)>, &[PgNamespaceOid]) {
        (
            self.tables.iter().map(|t| (t.relid, t.except)).collect(),
            &self.schemas,
        )
    }

    /// A dropped relation leaves the publication.
    pub(crate) fn forget_relation(&mut self, relid: PgClassOid) {
        self.tables.retain(|t| t.relid != relid);
    }

    /// A dropped schema leaves the publication.
    pub(crate) fn forget_schema(&mut self, nsoid: PgNamespaceOid) {
        self.schemas.retain(|&s| s != nsoid);
    }

    /// Whether the publication lists table `relid`.
    /// The `pg_publication_rel` identity of table `relid`, if listed.
    pub(crate) fn relation_oid(&self, relid: PgClassOid) -> Option<crate::oid::PgGenericOid> {
        self.tables.iter().find(|t| t.relid == relid)?.oid
    }

    /// The table whose `pg_publication_rel` identity is `oid`, if listed.
    pub(crate) fn relation_with_oid(&self, oid: crate::oid::PgGenericOid) -> Option<PgClassOid> {
        self.tables
            .iter()
            .find(|t| t.oid == Some(oid))
            .map(|t| t.relid)
    }
}
