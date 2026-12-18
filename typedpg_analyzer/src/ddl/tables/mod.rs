//! CREATE TABLE and ALTER TABLE DDL handlers.

use typedpg_pg_query::ast::{
    self, AlterTableCmd, AlterTableStmt, AlterTableType, ConstrType, CreateStmt, DropBehavior,
};

use crate::oid::{PgClassOid, PgConstraintOid, PgTypeOid};
use crate::pg_catalog::{
    AttGenerated, AttIdentity, ConType, PgAttribute, PgClass, PgConstraint, PgIndex, PgInherits,
    PgType, RelKind, TypCategory, TypStorage, TypType,
};

use super::DdlError;
use super::util::{ensure_range_var, format_type_for_message, lookup_type_name, range_var_names};
use super::views;
use crate::pg_catalog::PgCatalog;
use crate::qualified_name::QualifiedName;

/// Pending `pg_constraint` row built up while walking a `CreateStmt`:
/// `(conname, contype, conkey, confrelid, confkey)`. Materialized into
/// real catalog rows after all FK targets have been validated.
/// CHECK constraints also carry their definition and whether they are
/// ENFORCED; then come DEFERRABLE, the INCLUDE columns, and whether a key
/// is WITHOUT OVERLAPS.
type PendingConstraint = (
    ConName,
    ConType,
    Vec<i16>,
    Option<PgClassOid>,
    Vec<i16>,
    Option<(check_inherit::CheckDef, bool)>,
    bool,
    Vec<i16>,
    bool,
);

/// A constraint's name: the explicit one, or PG's generated
/// `<table>[_<addition>]_<label>` — unique among the schema's relations for
/// an index-backed constraint (ChooseRelationName), among its constraints
/// otherwise (ChooseConstraintName).
#[derive(Clone, Debug)]
enum ConName {
    Explicit(String),
    Relation {
        addition: String,
        label: &'static str,
    },
    Constraint {
        addition: String,
        label: &'static str,
    },
}

impl ConName {
    fn from_explicit(conname: &str, default: ConName) -> ConName {
        if conname.is_empty() {
            default
        } else {
            ConName::Explicit(conname.to_owned())
        }
    }

    fn is_explicit(&self) -> bool {
        matches!(self, ConName::Explicit(_))
    }

    fn resolve(&self, interp: &PgCatalog, relid: PgClassOid) -> String {
        match self {
            ConName::Explicit(name) => name.clone(),
            ConName::Relation { addition, label } => {
                let nsoid = interp.pg_class.get(&relid).map(|c| c.relnamespace);
                let relname = relname_of(interp, relid);
                match nsoid {
                    Some(ns) => super::util::choose_constraint_index_name(
                        interp, ns, &relname, addition, label,
                    ),
                    None => super::util::make_object_name(&relname, addition, label),
                }
            }
            ConName::Constraint { addition, label } => {
                inherit::choose_constraint_name(interp, relid, addition, label)
            }
        }
    }
}

/// ComputePartitionAttrs: a key expression whose transformed form is a
/// plain column — `(a)`, `((t).a)`, `(a::int)` of an int column, under
/// COLLATE clauses — is that column ("User wrote "(column)" or "(column
/// COLLATE something)". Treat it like simple attribute anyway"); the
/// spec with such keys written as columns (the COLLATE as the key's).
fn canonical_partition_spec(
    interp: &PgCatalog,
    relid: PgClassOid,
    spec: &typedpg_pg_query::ast::PartitionSpec,
) -> typedpg_pg_query::ast::PartitionSpec {
    let mut spec = spec.clone();
    for elem in &mut spec.part_params {
        let Some(ast::Node::PartitionElem(pe)) = elem.as_mut() else {
            continue;
        };
        if !pe.name.is_empty() {
            continue;
        }
        let Some(attnum) = crate::ddl::indexes::expression_column(interp, relid, pe.expr.as_ref())
            .filter(|&a| a > 0)
        else {
            continue;
        };
        let Some(name) = interp
            .attributes_of(relid)
            .iter()
            .find(|a| a.attnum == attnum)
            .map(|a| a.attname.clone())
        else {
            continue;
        };
        // The outermost COLLATE clause is the key's collation, unless the
        // key has its own.
        if pe.collation.is_empty()
            && let Some(ast::Node::CollateClause(c)) = pe.expr.take()
        {
            pe.collation = c.collname.clone();
        }
        pe.name = name;
        pe.expr = None;
    }
    spec
}

/// A CHECK constraint's `conkey`: the columns its expression reads, in
/// the order it reads them (StoreRelCheck's pull_var_clause, duplicates
/// dropped). DROP COLUMN drops the constraints whose key contains the
/// column.
fn check_conkey(
    interp: &PgCatalog,
    relid: PgClassOid,
    expr: Option<&typedpg_pg_query::ast::Node>,
) -> Vec<i16> {
    check_columns(interp, relid, expr)
        .into_iter()
        .map(|(_, attnum)| attnum)
        .collect()
}

/// The columns (user or system) a CHECK expression of `relid` reads, in
/// the order it reads them, each once: a column reference, or a field
/// selection on the relation's whole row (`(t).a`, which transformIndirection
/// turns into the column's Var).
fn check_columns(
    interp: &PgCatalog,
    relid: PgClassOid,
    expr: Option<&typedpg_pg_query::ast::Node>,
) -> Vec<(String, i16)> {
    let selections = super::util::relation_row_selections(interp, relid, expr);
    // The references in source order (the walk's order is not): the
    // transformed expression's Vars come in the same order.
    let mut refs: Vec<(i32, &str)> = Vec::new();
    if let Some(inner) = expr {
        for (n, ..) in inner.nodes() {
            let typedpg_pg_query::NodeRef::ColumnRef(cr) = n else {
                continue;
            };
            let name = match selections.iter().find(|(r, _)| std::ptr::eq(*r, cr)) {
                Some((_, field)) => Some(*field),
                None if whole_row_reference(interp, relid, cr) => Some(""),
                None => cr
                    .fields
                    .last()
                    .and_then(|n| super::util::node_string(n.as_ref())),
            };
            if let Some(name) = name {
                refs.push((cr.location, name));
            }
        }
    }
    refs.sort_by_key(|&(location, _)| location);
    let mut columns: Vec<(String, i16)> = Vec::new();
    for (_, name) in refs {
        // A whole-row reference is a Var of attno 0.
        let attnum = if name.is_empty() {
            Some(0)
        } else {
            check_column_attnum(interp, relid, name)
        };
        if let Some(attnum) = attnum
            && !columns.iter().any(|(_, a)| *a == attnum)
        {
            columns.push((name.to_owned(), attnum));
        }
    }
    columns
}

/// Whether a column reference of a CHECK expression of `relid` is the
/// relation's whole row: `t` (no column of that name) or `t.*`.
fn whole_row_reference(
    interp: &PgCatalog,
    relid: PgClassOid,
    cr: &typedpg_pg_query::ast::ColumnRef,
) -> bool {
    let relname = relname_of(interp, relid);
    match cr.fields.as_slice() {
        [only] => super::util::node_string(only.as_ref())
            .is_some_and(|n| n == relname && interp.attribute_by_name(relid, n).is_none()),
        [.., star] => matches!(star, Some(typedpg_pg_query::ast::Node::AStar(_))),
        [] => false,
    }
}

/// The attnum of the column `name` a CHECK expression of `relid` reads: a
/// column of the relation, or a system column (`tableoid`, `ctid`…).
fn check_column_attnum(interp: &PgCatalog, relid: PgClassOid, name: &str) -> Option<i16> {
    interp
        .attribute_by_name(relid, name)
        .map(|a| a.attnum)
        .or_else(|| {
            crate::pg_catalog::SYSTEM_COLUMNS
                .iter()
                .find(|(n, ..)| *n == name)
                .map(|&(.., attnum)| attnum)
        })
}

/// The name addition for a CHECK constraint (AddRelationNewConstraints):
/// the one column its expression reads, or nothing when it reads none or
/// several.
fn check_name_addition(
    interp: &PgCatalog,
    relid: PgClassOid,
    expr: Option<&typedpg_pg_query::ast::Node>,
) -> String {
    // A whole-row reference has no name (get_attname of attno 0).
    match check_columns(interp, relid, expr).as_slice() {
        [(one, attnum)] if *attnum != 0 => one.clone(),
        _ => String::new(),
    }
}

/// Look up the `pg_class.relname` for `relid`. Used to produce PG-aligned
/// error messages of the form `column "X" of relation "T" does not exist` —
/// the analyzer's `pglite_sanity` cross-check requires this exact prefix.
fn relname_of(interp: &PgCatalog, relid: PgClassOid) -> String {
    interp
        .pg_class
        .get(&relid)
        .map(|c| c.relname.clone())
        .unwrap_or_else(|| format!("oid={relid}"))
}

/// Build a PG-shaped `column "X" of relation "T" does not exist` message.
fn column_not_found_msg(interp: &PgCatalog, relid: PgClassOid, col: &str) -> String {
    let rel = relname_of(interp, relid);
    format!("column \"{col}\" of relation \"{rel}\" does not exist")
}

/// Build a PG-shaped `column "X" of relation "T" already exists` message.
fn column_exists_msg(interp: &PgCatalog, relid: PgClassOid, col: &str) -> String {
    let rel = relname_of(interp, relid);
    format!("column \"{col}\" of relation \"{rel}\" already exists")
}

// ─── CREATE TABLE ───────────────────────────────────────────────────────────

pub fn create_table(interp: &mut PgCatalog, stmt: &CreateStmt) -> Result<(), DdlError> {
    let rv = stmt
        .relation
        .as_ref()
        .ok_or_else(|| DdlError::Parse("CREATE TABLE without relation".into()))?;

    let (nsoid, name) = ensure_range_var(interp, rv)?;

    if interp.class_by_qname.contains_key(&(nsoid, name.clone())) && stmt.if_not_exists {
        return Ok(());
    }
    // transformCreateStmt.
    if stmt.partspec.is_some() && rv.relpersistence == "u" {
        return Err(DdlError::UnsupportedDdl(
            "partitioned tables cannot be unlogged".into(),
        ));
    }
    if stmt.partspec.is_some() && !stmt.inh_relations.is_empty() && stmt.partbound.is_none() {
        return Err(DdlError::Parse(
            "cannot create partitioned table as inheritance child".into(),
        ));
    }
    super::util::check_relation_name_free(interp, nsoid, &name)?;
    check_tablespace_placement(interp, &stmt.tablespacename)?;
    // The indexes of its PRIMARY KEY / UNIQUE / EXCLUDE constraints
    // (USING INDEX TABLESPACE), created by DefineIndex.
    for elt in stmt.constraints.iter().chain(stmt.table_elts.iter()) {
        match elt.as_ref() {
            Some(ast::Node::Constraint(c)) => check_tablespace_placement(interp, &c.indexspace)?,
            Some(ast::Node::ColumnDef(cd)) => {
                for c in &cd.constraints {
                    if let Some(ast::Node::Constraint(c)) = c.as_ref() {
                        check_tablespace_placement(interp, &c.indexspace)?;
                    }
                }
            }
            _ => {}
        }
    }

    let mut pk_columns: Vec<String> = Vec::new();

    // First pass: extract table-level PRIMARY KEY constraint keys, and
    // validate any table-level CHECK constraint expressions for volatility.
    for elt in stmt.constraints.iter().chain(stmt.table_elts.iter()) {
        // PG does *not* enforce volatility on CHECK constraints at DDL
        // time — it only warns at runtime if the CHECK turns out to be
        // mutable. Indexes and GENERATED expressions are still checked
        // (further down). Skip the volatility walk for CHECK to stay
        // aligned with PG, otherwise the analyzer would reject DDL that
        // PG happily accepts.
        if let Some(ast::Node::Constraint(c)) = elt.as_ref()
            && c.contype == ConstrType::ConstrPrimary
        {
            for key_node in &c.keys {
                if let Some(ast::Node::String(s)) = key_node.as_ref() {
                    pk_columns.push(s.sval.clone());
                }
            }
        }
    }

    // Assemble the column list: OF type, LIKE, INHERITS / PARTITION OF.
    let merge::AssembledColumns {
        mut columns,
        parents,
        likes,
    } = merge::assemble_columns(interp, stmt, &pk_columns)?;

    // transformIndexConstraints: one PRIMARY KEY at most.
    let column_pks = stmt
        .table_elts
        .iter()
        .filter_map(|e| match e.as_ref()? {
            ast::Node::ColumnDef(cd) => Some(cd),
            _ => None,
        })
        .flat_map(|cd| cd.constraints.iter())
        .filter(|n| {
            matches!(n.as_ref(), Some(ast::Node::Constraint(c))
                if c.contype == ConstrType::ConstrPrimary)
        })
        .count();
    let table_pks = stmt
        .constraints
        .iter()
        .chain(stmt.table_elts.iter())
        .filter(|n| {
            matches!(n.as_ref(), Some(ast::Node::Constraint(c))
                if c.contype == ConstrType::ConstrPrimary)
        })
        .count();
    if column_pks + table_pks > 1 {
        return Err(DdlError::Parse(format!(
            "multiple primary keys for table \"{name}\" are not allowed"
        )));
    }

    // Key columns of table-level PRIMARY KEY / UNIQUE constraints must
    // exist (inherited and LIKE columns count); PRIMARY KEY marks them NOT
    // NULL (`transformIndexConstraint`).
    for elt in stmt.constraints.iter().chain(stmt.table_elts.iter()) {
        let Some(ast::Node::Constraint(c)) = elt.as_ref() else {
            continue;
        };
        let is_primary = c.contype == ConstrType::ConstrPrimary;
        let is_not_null = c.contype == ConstrType::ConstrNotnull;
        // transformTableConstraint.
        if is_not_null && c.is_no_inherit && stmt.partspec.is_some() {
            return Err(DdlError::UnsupportedDdl(
                "not-null constraints on partitioned tables cannot be NO INHERIT".into(),
            ));
        }
        if !is_primary && !is_not_null && c.contype != ConstrType::ConstrUnique {
            continue;
        }
        for key in c
            .keys
            .iter()
            .filter_map(|n| super::util::node_string(n.as_ref()))
        {
            // transformIndexConstraint takes a system column as found, and
            // DefineIndex refuses it; AddRelationNotNullConstraints refuses
            // a not-null constraint on one.
            if !columns.iter().any(|col| col.name == key)
                && crate::pg_catalog::SYSTEM_COLUMNS
                    .iter()
                    .any(|(n, ..)| *n == key)
            {
                return Err(DdlError::UnsupportedDdl(if is_not_null {
                    format!("cannot add not-null constraint on system column \"{key}\"")
                } else {
                    "index creation on system columns is not supported".to_owned()
                }));
            }
            let Some(col) = columns.iter_mut().find(|col| col.name == key) else {
                return Err(DdlError::Parse(if is_not_null {
                    format!("column \"{key}\" of relation \"{name}\" does not exist")
                } else {
                    format!("column \"{key}\" named in key does not exist")
                }));
            };
            // AddRelationNotNullConstraints: a column's not-null
            // specifications (column-level first, then table-level) merge
            // into one constraint; their names and NO INHERIT flags must
            // agree.
            if is_not_null && col.nn_local {
                if col.nn_no_inherit != c.is_no_inherit {
                    return Err(DdlError::Parse(format!(
                        "conflicting NO INHERIT declaration for not-null constraint on column \
                         \"{key}\""
                    )));
                }
                if let Some(existing) = col.nn_name.as_ref()
                    && !c.conname.is_empty()
                    && *existing != c.conname
                {
                    return Err(DdlError::Parse(format!(
                        "conflicting not-null constraint names \"{existing}\" and \"{}\"",
                        c.conname
                    )));
                }
            }
            if is_not_null {
                col.nn_no_inherit = c.is_no_inherit;
                if !c.conname.is_empty() {
                    col.nn_name = Some(c.conname.clone());
                }
            }
            if is_primary || is_not_null {
                col.not_null = true;
                col.nn_local = true;
            }
        }
    }
    // Two columns' not-null constraints may not share a given name.
    let mut given_names: Vec<&str> = Vec::new();
    for col in &columns {
        if let Some(n) = col.nn_name.as_deref() {
            if given_names.contains(&n) {
                return Err(DdlError::DuplicateObject(format!(
                    "constraint \"{n}\" for relation \"{name}\" already exists"
                )));
            }
            given_names.push(n);
        }
    }

    // transformIndexConstraint: so must their INCLUDE columns.
    for elt in stmt.constraints.iter().chain(stmt.table_elts.iter()) {
        let Some(ast::Node::Constraint(c)) = elt.as_ref() else {
            continue;
        };
        for key in c
            .including
            .iter()
            .filter_map(|n| super::util::node_string(n.as_ref()))
        {
            if !columns.iter().any(|col| col.name == key) {
                return Err(DdlError::Parse(format!(
                    "column \"{key}\" named in key does not exist"
                )));
            }
        }
    }

    // Allocate OIDs for the relation row, its composite type, and the array
    // type wrapping the composite.
    let class_oid = PgClassOid::from_nonzero(interp.alloc_oid()?);
    let composite_oid = PgTypeOid::from_nonzero(interp.alloc_oid()?);
    let array_oid = PgTypeOid::from_nonzero(interp.alloc_oid()?);

    interp.insert_pg_class(PgClass {
        oid: class_oid,
        relname: name.clone(),
        relnamespace: nsoid,
        relkind: if stmt.partspec.is_some() {
            RelKind::Partitioned
        } else {
            RelKind::Table
        },
        reltype: Some(composite_oid),
    });
    if let Some(tn) = stmt.of_typename.as_ref() {
        let of_type = lookup_type_name(tn, interp)?;
        typed::set_of_type(interp, class_oid, of_type);
    }
    if Some(nsoid) == interp.temp_namespace {
        interp.relpersistence.insert(class_oid, 't');
    } else if rv.relpersistence == "u" {
        interp.relpersistence.insert(class_oid, 'u');
    }
    // ON COMMIT applies to temporary tables only (transformCreateStmt).
    use typedpg_pg_query::ast::OnCommitAction;
    match stmt.oncommit {
        OnCommitAction::OncommitNoop => {}
        action => {
            if Some(nsoid) != interp.temp_namespace {
                return Err(DdlError::UnsupportedDdl(
                    "ON COMMIT can only be used on temporary tables".into(),
                ));
            }
            if action == OnCommitAction::OncommitDrop {
                interp.on_commit_drop.push(class_oid);
            }
        }
    }
    // BuildDescForRelation: each column definition's STORAGE and
    // COMPRESSION, for the column's final type. A STORAGE clause is only
    // looked at when the merged definition has no storage mode of its own
    // (an inherited column's is its parent's).
    let mut storage_clauses: Vec<(String, TypStorage)> = Vec::new();
    for elt in &stmt.table_elts {
        if let Some(ast::Node::ColumnDef(cd)) = elt.as_ref()
            && let Some(col) = columns.iter().find(|c| c.name == cd.colname)
        {
            if col.storage.is_none() && !cd.storage_name.is_empty() {
                let storage =
                    column_options::get_attribute_storage(interp, col.type_oid, &cd.storage_name)?;
                storage_clauses.push((cd.colname.clone(), storage));
            }
            if !cd.compression.is_empty() {
                column_options::get_attribute_compression(interp, col.type_oid, &cd.compression)?;
            }
        }
    }
    // CheckAttributeNamesTypes (heap_create_with_catalog): no column may
    // take a system column's name, then each column's type is checked.
    check_attribute_names_types(interp, &columns)?;
    for (i, col) in columns.iter().enumerate() {
        interp.insert_pg_attribute(PgAttribute {
            attrelid: class_oid,
            attname: col.name.clone(),
            atttypid: col.type_oid,
            attnum: (i + 1) as i16,
            attnotnull: col.not_null,
            atthasdef: col.has_default,
            attgenerated: col.generated,
            atttypmod: col.typmod,
            attidentity: col.identity,
            attcollation: col.collation,
            attislocal: col.is_local,
            attinhcount: col.inhcount,
        });
        if col.uncertain_collation {
            interp
                .uncertain_collations
                .insert((class_oid, (i + 1) as i16));
        }
    }
    // attstorage: the merged definition's (a parent's, a LIKE ...
    // INCLUDING STORAGE source's), else the STORAGE clause's.
    for (i, col) in columns.iter().enumerate() {
        let storage = col.storage.or_else(|| {
            storage_clauses
                .iter()
                .find(|(n, _)| *n == col.name)
                .map(|(_, s)| *s)
        });
        if let Some(storage) = storage {
            column_options::record_attr_storage(interp, class_oid, (i + 1) as i16, storage);
        }
        // attcompression: the merged definition's method (MergeAttributes).
        if let Some(method) = col.compression.as_deref() {
            let method = column_options::get_attribute_compression(interp, col.type_oid, method)?;
            column_options::record_attr_compression(interp, class_oid, (i + 1) as i16, method);
        }
    }
    let phys = crate::ddl::types::TypePhysical::COMPOSITE;
    // An autogenerated array type named like the row type moves aside.
    crate::ddl::types::claim_type_name(interp, nsoid, &name)?;
    interp.insert_pg_type(PgType {
        oid: composite_oid,
        typname: name.clone(),
        typnamespace: nsoid,
        typtype: TypType::Composite,
        typcategory: TypCategory::Composite,
        typispreferred: false,
        typrelid: Some(class_oid),
        typelem: None,
        typarray: Some(array_oid),
        typbasetype: None,
        typnotnull: false,
        typtypmod: None,
        typcollation: None,
        typstorage: TypStorage::Extended,
        typlen: phys.typlen,
        typbyval: phys.typbyval,
        typalign: phys.typalign,
        typsubscript: phys.typsubscript,
        typisdefined: true,
        typdelim: ',',
    });

    // Array type for the composite (makeArrayTypeName: `_<name>`, unless
    // that is taken).
    let phys = crate::ddl::types::TypePhysical::array(interp, composite_oid);
    let array_name = crate::ddl::types::make_array_type_name(interp, nsoid, &name);
    interp.insert_pg_type(PgType {
        oid: array_oid,
        typname: array_name,
        typnamespace: nsoid,
        typtype: TypType::Base,
        typcategory: TypCategory::Array,
        typispreferred: false,
        typrelid: None,
        typelem: Some(composite_oid),
        typarray: None,
        typbasetype: None,
        typnotnull: false,
        typtypmod: None,
        typcollation: None,
        typstorage: TypStorage::Extended,
        typlen: phys.typlen,
        typbyval: phys.typbyval,
        typalign: phys.typalign,
        typsubscript: phys.typsubscript,
        typisdefined: true,
        typdelim: ',',
    });

    // Default expressions carried over from parents / LIKE sources (a
    // local DEFAULT, recorded while validating below, overrides them), and
    // serial's `nextval(...)`, a bigint.
    for (i, col) in columns.iter().enumerate() {
        let attnum = (i + 1) as i16;
        if col.owned_sequence == Some(crate::pg_catalog::DepType::Auto) {
            interp
                .attr_default_types
                .insert((class_oid, attnum), crate::pg_catalog::oid::INT8);
            interp.attr_default_exprs.insert(
                (class_oid, attnum),
                check_inherit::StoredExpr::Serial(class_oid, attnum),
            );
            continue;
        }
        // A generation expression written here is cooked below.
        if !col.has_default || (col.generated.is_some() && col.local_default) {
            continue;
        }
        let inherited = parents
            .iter()
            .chain(likes.iter().map(|l| &l.source))
            .find_map(|&src| {
                let src_attnum = interp.attribute_by_name(src, &col.name)?.attnum;
                let default_type = interp.attr_default_types.get(&(src, src_attnum)).copied()?;
                Some((src, src_attnum, default_type))
            });
        if let Some((src, src_attnum, default_type)) = inherited {
            interp
                .attr_default_types
                .insert((class_oid, attnum), default_type);
            if let Some(text) = interp.attr_default_exprs.get(&(src, src_attnum)).cloned() {
                interp.attr_default_exprs.insert((class_oid, attnum), text);
            }
            // An inherited generation expression reads the same-named
            // columns here (map_variable_attnos).
            if let Some(refs) = interp.generated_refs.get(&(src, src_attnum)).cloned() {
                let mapped: Vec<i16> = refs
                    .iter()
                    .filter_map(|&r| {
                        // A system column is the same one everywhere.
                        if r < 0 {
                            return Some(r);
                        }
                        let name = interp
                            .attributes_of(src)
                            .iter()
                            .find(|a| a.attnum == r)?
                            .attname
                            .clone();
                        interp.attribute_by_name(class_oid, &name).map(|a| a.attnum)
                    })
                    .collect();
                interp.generated_refs.insert((class_oid, attnum), mapped);
            }
            // The copied default expression depends on what the source's
            // does (its sequences, routines, types…).
            let src_obj = crate::oid::PgGenericOid::from_nonzero(src.into_nonzero());
            let copied: Vec<crate::pg_catalog::PgDepend> = interp
                .iter_pg_depend()
                .filter(|d| {
                    d.classid == crate::pg_catalog::PG_CLASS_RELID
                        && d.objid == src_obj
                        && d.objsubid == src_attnum
                        && d.deptype == crate::pg_catalog::DepType::Normal
                })
                .map(|d| crate::pg_catalog::PgDepend {
                    objid: crate::oid::PgGenericOid::from_nonzero(class_oid.into_nonzero()),
                    objsubid: attnum,
                    ..d.clone()
                })
                .collect();
            for row in copied {
                interp.add_dependency(row);
            }
        }
    }
    let owner = super::roles::current_role(interp);
    for (i, col) in columns.iter().enumerate() {
        if let Some(deptype) = col.owned_sequence {
            super::sequences::create_owned_sequence(
                interp,
                class_oid,
                (i + 1) as i16,
                deptype,
                &col.identity_options,
                col.sequence_of_column_type,
                owner,
            )?;
        }
    }
    for (i, &parent) in parents.iter().enumerate() {
        interp.pg_inherits.push(PgInherits {
            inhrelid: class_oid,
            inhparent: parent,
            inhseqno: (i + 1) as i32,
        });
    }
    if let (Some(bound), Some(&parent)) = (stmt.partbound.as_ref(), parents.first()) {
        partbound::add_partition_bound(interp, parent, class_oid, bound)?;
    }

    // transformPartitionSpec / ComputePartitionAttrs: the key columns and
    // expressions, and their operator classes.
    let canonical_spec = stmt
        .partspec
        .as_ref()
        .map(|spec| canonical_partition_spec(interp, class_oid, spec));
    if let Some(spec) = canonical_spec.as_ref() {
        use typedpg_pg_query::ast::PartitionStrategy;
        let strategy = Some(spec.strategy);
        // DefineRelation: PARTITION_MAX_KEYS (= INDEX_MAX_KEYS).
        if spec.part_params.len() > crate::ddl::indexes::INDEX_MAX_KEYS {
            return Err(DdlError::UnsupportedDdl(format!(
                "cannot partition using more than {} columns",
                crate::ddl::indexes::INDEX_MAX_KEYS
            )));
        }
        if strategy == Some(PartitionStrategy::List) && spec.part_params.len() > 1 {
            return Err(DdlError::Parse(
                "cannot use \"list\" partition strategy with more than one column".into(),
            ));
        }
        let am = if strategy == Some(PartitionStrategy::Hash) {
            "hash"
        } else {
            "btree"
        };
        let mut key = Vec::new();
        // Every column the key reads (has_partition_attrs).
        let mut key_attrs: Vec<i16> = Vec::new();
        for (keycol, elem) in spec.part_params.iter().enumerate() {
            let Some(ast::Node::PartitionElem(pe)) = elem.as_ref() else {
                continue;
            };
            let key_type = if pe.name.is_empty() {
                key.push(0);
                if pe.expr.is_none() {
                    continue;
                }
                let expr = &pe.expr;
                crate::ddl::expr_kind::check_expr_kind(
                    interp,
                    expr.as_ref(),
                    crate::ddl::expr_kind::ExprKind::PartitionExpression,
                )?;
                // A partitioned table has no rows: the key is never
                // evaluated here.
                let typ = match crate::ddl::volatile::infer_unexecuted(
                    interp,
                    class_oid,
                    expr.as_ref(),
                    None,
                ) {
                    Some(Err(e)) => return Err(DdlError::UnsupportedDdl(e.to_string())),
                    Some(Ok(t)) => {
                        // ComputePartitionAttrs: CheckAttributeType on the
                        // expression's type and collation, before the key's
                        // COLLATE clause applies.
                        if t.no_collation.is_some() {
                            return Err(DdlError::Parse(format!(
                                "no collation was derived for partition key column {} with \
                                 collatable type {}",
                                keycol + 1,
                                crate::ddl::util::format_type_for_message(interp, t.type_oid)
                            )));
                        }
                        Some(t.type_oid)
                    }
                    None => None,
                };
                // ComputePartitionAttrs: the expression's type must be a
                // storable one (not `record`).
                if let Some(typ) = typ {
                    generated::check_partition_key_type(interp, keycol + 1, typ)?;
                }
                // ComputePartitionAttrs: the columns the expression reads —
                // all of them through a whole-row reference — may be neither
                // system nor generated columns.
                let mut read: Vec<i16> = Vec::new();
                let mut whole_row_read = false;
                if let Some(inner) = expr.as_ref() {
                    // `(p).a` reads the column `a` (transformIndirection).
                    let selections =
                        super::util::relation_row_selections(interp, class_oid, expr.as_ref());
                    for (n, ..) in inner.nodes() {
                        let typedpg_pg_query::NodeRef::ColumnRef(cr) = n else {
                            continue;
                        };
                        let selected = selections
                            .iter()
                            .find(|(r, _)| std::ptr::eq(*r, cr))
                            .map(|&(_, f)| f);
                        let whole_row = selected.is_none()
                            && match cr.fields.as_slice() {
                                [.., last]
                                    if matches!(last.as_ref(), Some(ast::Node::AStar(_))) =>
                                {
                                    true
                                }
                                [only] => {
                                    super::util::node_string(only.as_ref()).is_some_and(|f| {
                                        f == name
                                            && interp.attribute_by_name(class_oid, f).is_none()
                                    })
                                }
                                _ => false,
                            };
                        if whole_row {
                            // Every column, for the generated column check
                            // (ComputePartitionAttrs); not a key column
                            // (has_partition_attrs sees attribute 0).
                            whole_row_read = true;
                            continue;
                        }
                        let Some(col) = selected.or_else(|| {
                            cr.fields
                                .last()
                                .and_then(|n| super::util::node_string(n.as_ref()))
                        }) else {
                            continue;
                        };
                        match interp.attribute_by_name(class_oid, col) {
                            Some(attr) => read.push(attr.attnum),
                            None if crate::pg_catalog::SYSTEM_COLUMNS
                                .iter()
                                .any(|(n, ..)| *n == col) =>
                            {
                                return Err(DdlError::Parse(
                                    "partition key expressions cannot contain system column \
                                     references"
                                        .into(),
                                ));
                            }
                            None => {}
                        }
                    }
                }
                read.sort_unstable();
                key_attrs.extend(read.iter().copied());
                if whole_row_read {
                    interp.partition_key_whole_row.insert(class_oid);
                    read.extend(interp.attributes_of(class_oid).iter().map(|a| a.attnum));
                    read.sort_unstable();
                    read.dedup();
                }
                if let Some(generated) = read.iter().find_map(|&attnum| {
                    interp
                        .attributes_of(class_oid)
                        .iter()
                        .find(|a| a.attnum == attnum && a.attgenerated.is_some())
                }) {
                    return Err(DdlError::Parse(format!(
                        "cannot use generated column in partition key (Column \"{}\" is a \
                         generated column.)",
                        generated.attname
                    )));
                }
                // ComputePartitionAttrs: mutable functions, then a key
                // the planner folds to a constant.
                crate::ddl::volatile::check_no_volatile(
                    expr.as_ref(),
                    crate::ddl::volatile::ExprLocation::PartitionKey,
                    interp,
                )?;
                crate::ddl::volatile::check_mutability(
                    interp,
                    class_oid,
                    expr.as_ref(),
                    crate::ddl::volatile::ExprLocation::PartitionKey,
                )?;
                let reads_columns = expr.as_ref().is_some_and(|inner| {
                    inner
                        .nodes()
                        .any(|(n, ..)| matches!(n, typedpg_pg_query::NodeRef::ColumnRef(_)))
                });
                if !reads_columns {
                    return Err(DdlError::Parse(
                        "cannot use constant expression as partition key".into(),
                    ));
                }
                typ
            } else {
                if crate::pg_catalog::SYSTEM_COLUMNS
                    .iter()
                    .any(|(n, ..)| *n == pe.name)
                {
                    return Err(DdlError::Parse(format!(
                        "cannot use system column \"{}\" in partition key",
                        pe.name
                    )));
                }
                let Some(attr) = interp.attribute_by_name(class_oid, &pe.name).cloned() else {
                    return Err(DdlError::Parse(format!(
                        "column \"{}\" named in partition key does not exist",
                        pe.name
                    )));
                };
                if attr.attgenerated.is_some() {
                    return Err(DdlError::Parse(format!(
                        "cannot use generated column in partition key (Column \"{}\" is a \
                         generated column.)",
                        pe.name
                    )));
                }
                key.push(attr.attnum);
                key_attrs.push(attr.attnum);
                Some(attr.atttypid)
            };
            // ComputePartitionAttrs: the COLLATE clause names an existing
            // collation (get_collation_oid), of a collatable key.
            if !pe.collation.is_empty() {
                crate::ddl::collations::collation_of_clause(interp, &pe.collation)?;
                if let Some(typ) = key_type
                    && interp
                        .pg_type
                        .get(&interp.unwrap_domain(typ))
                        .is_some_and(|t| t.typcollation.is_none())
                {
                    return Err(DdlError::Parse(format!(
                        "collations are not supported by type {}",
                        crate::ddl::util::format_type_for_message(interp, typ)
                    )));
                }
            }
            if let Some(typ) = key_type {
                crate::ddl::opclass::resolve_index_opclass(interp, &pe.opclass, typ, am)?;
            }
        }
        interp.partition_keys.insert(class_oid, key);
        key_attrs.sort_unstable();
        key_attrs.dedup();
        interp.partition_key_attrs.insert(class_oid, key_attrs);
        partbound::record_partition_spec(interp, class_oid, spec);
        let key_exprs: Vec<Option<&typedpg_pg_query::ast::Node>> = spec
            .part_params
            .iter()
            .filter_map(|elem| match elem.as_ref() {
                Some(ast::Node::PartitionElem(pe)) if pe.name.is_empty() => {
                    pe.expr.is_some().then_some(pe.expr.as_ref())
                }
                _ => None,
            })
            .collect();
        crate::ddl::depend::record_partition_key_expressions(interp, class_oid, &key_exprs);
        interp.partition_key_exprs.insert(
            class_oid,
            key_exprs
                .iter()
                .map(|e| crate::ddl::indexes::serialize_node(*e))
                .collect(),
        );
    }

    // DefineRelation: the table access method.
    if !stmt.access_method.is_empty() {
        crate::ddl::opclass::check_table_am(interp, &stmt.access_method)?;
    }
    // heap_reloptions / partitioned_table_reloptions; a partitioned
    // table's `toast.` options are checked as a TOAST table's
    // (heap_reloptions(RELKIND_TOASTVALUE)), though it has none.
    if stmt.partspec.is_some() {
        crate::ddl::reloptions::check_reloptions(
            &crate::ddl::reloptions::without_toast_options(&stmt.options),
            crate::ddl::reloptions::RelOptKind::Partitioned,
            false,
            true,
        )?;
        crate::ddl::reloptions::check_reloptions(
            &crate::ddl::reloptions::toast_options(&stmt.options),
            crate::ddl::reloptions::RelOptKind::Heap,
            false,
            false,
        )?;
    } else {
        crate::ddl::reloptions::check_reloptions(
            &stmt.options,
            crate::ddl::reloptions::RelOptKind::Heap,
            false,
            true,
        )?;
        crate::ddl::reloptions::note_user_catalog_table(
            interp,
            class_oid,
            &stmt.options,
            false,
            false,
        );
    }

    // Type-check CHECK and `GENERATED ... STORED` expressions against the
    // freshly-built table. CHECK must produce `bool`; the generated
    // expression must be assignable to the column's declared type.
    validate_constraint_expressions(interp, class_oid, &name, stmt)?;

    // DefineRelation: a partition gets copies of its parent's indexes
    // before its own are created (so a PRIMARY KEY of its own is a second
    // one).
    let partition_parent = interp
        .pg_inherits
        .iter()
        .find(|i| i.inhrelid == class_oid)
        .map(|i| i.inhparent)
        .filter(|_| stmt.partbound.is_some());
    if let Some(parent) = partition_parent {
        partidx::clone_parent_indexes(interp, parent, class_oid)?;
    }
    // CloneForeignKeyConstraints: a partition gets its parent's foreign
    // keys before its own constraints are added — after its indexes, which
    // the rows for a referenced partition depend on.
    if stmt.partbound.is_some()
        && let Some(&parent) = parents.first()
    {
        foreign_keys::clone_parent_fks(interp, parent, class_oid)?;
    }
    // Emit pg_constraint rows so ON CONFLICT, DROP CASCADE, and FK
    // dependency checks can consult them later. FK validation runs here.
    let pending_fks = emit_constraints(interp, class_oid, &name, stmt, &|interp| {
        inherit::record_not_nulls(interp, class_oid, &columns)
    })?;
    check_inherit::inherit_parent_checks(interp, class_oid)?;
    if let Some(parent) = partition_parent {
        crate::ddl::triggers::clone_row_triggers_to_partition(interp, parent, class_oid)?;
    }
    for like in &likes {
        copy_like_constraints(interp, class_oid, &name, like)?;
    }
    constraints::add_pending_foreign_keys(interp, class_oid, pending_fks)?;

    // DefineRelation / heap_create_with_catalog: the relation's owner (the
    // current role), its default ACL, and — as dependent types — its row
    // type and that type's array.
    super::acl::relation_created(
        interp,
        class_oid,
        nsoid,
        owner,
        super::acl::DefaultAclClass::Table,
    );
    super::acl::type_created_dependent(interp, composite_oid, owner);
    super::acl::type_created_dependent(interp, array_oid, owner);

    // A new partition or inheritance child adds its rows to its ancestors'
    // scans: their views' nullability is derived again.
    if !parents.is_empty() {
        let tables = crate::ddl::views::hierarchy_of(interp, class_oid);
        crate::ddl::views::refresh_hierarchy_view_nullability(interp, tables, true);
    }

    Ok(())
}

/// get_tablespace_oid + DefineRelation / ATExecSetTableSpace's placement
/// rule: an empty name places nowhere (the default), `pg_global` holds only
/// the shared system catalogs, and any other tablespace named must exist —
/// `pg_default`, or one the migrations created.
pub(crate) fn check_tablespace_placement(
    interp: &PgCatalog,
    tablespace: &str,
) -> Result<(), DdlError> {
    if tablespace.is_empty() {
        return Ok(());
    }
    if tablespace == "pg_global" {
        return Err(DdlError::Parse(
            "only shared relations can be placed in pg_global tablespace".into(),
        ));
    }
    super::cluster::check_tablespace(interp, tablespace)
}

/// `ALTER {TABLE | INDEX | MATERIALIZED VIEW} ALL IN TABLESPACE a [OWNED
/// BY role, ...] SET TABLESPACE b` (AlterTableMoveAll): relations move
/// neither in to nor out of pg_global, and the roles must exist. Nothing
/// the analyzer models changes.
pub fn alter_table_move_all(
    interp: &PgCatalog,
    stmt: &typedpg_pg_query::ast::AlterTableMoveAllStmt,
) -> Result<(), DdlError> {
    if stmt.orig_tablespacename == "pg_global" || stmt.new_tablespacename == "pg_global" {
        return Err(DdlError::Parse(
            "cannot move relations in to or out of pg_global tablespace".into(),
        ));
    }
    // Both tablespaces (get_tablespace_oid) and the roles (roleSpecsToIds)
    // must exist.
    super::cluster::check_tablespace(interp, &stmt.orig_tablespacename)?;
    super::cluster::check_tablespace(interp, &stmt.new_tablespacename)?;
    for role in &stmt.roles {
        if let Some(ast::Node::RoleSpec(r)) = role.as_ref()
            && r.roletype == typedpg_pg_query::ast::RoleSpecType::RolespecCstring
            && !super::roles::role_is_known(interp, &r.rolename)
        {
            return Err(DdlError::TypeNotFound(super::role_not_exist_message(
                &r.rolename,
            )));
        }
    }
    Ok(())
}

/// CheckAttributeNamesTypes (heap.c) for a relation with storage: a column
/// may not take a system column's name, and its type must pass
/// CheckAttributeType.
fn check_attribute_names_types(
    interp: &PgCatalog,
    columns: &[ParsedColumn],
) -> Result<(), DdlError> {
    for col in columns {
        check_system_column_name(&col.name)?;
    }
    for col in columns {
        generated::check_attribute_type(
            interp,
            &col.name,
            col.type_oid,
            None,
            col.generated == Some(AttGenerated::Virtual),
        )?;
    }
    Ok(())
}

/// `name` is a system column of `relid` (`attnum < 0` in pg_attribute):
/// every relation with storage has them, views and composite types don't.
pub(crate) fn is_system_column_of(interp: &PgCatalog, relid: PgClassOid, name: &str) -> bool {
    interp
        .pg_class
        .get(&relid)
        .is_some_and(|c| !matches!(c.relkind, RelKind::View | RelKind::CompositeType))
        && crate::pg_catalog::SYSTEM_COLUMNS
            .iter()
            .any(|(n, ..)| *n == name)
}

/// ATExecColumnDefault / ATPrepAlterColumnType / ATExecDropIdentity / ...:
/// "cannot alter system column" for a system column of `relid`.
pub(crate) fn check_not_system_column(
    interp: &PgCatalog,
    relid: PgClassOid,
    name: &str,
) -> Result<(), DdlError> {
    if interp.attribute_by_name(relid, name).is_none() && is_system_column_of(interp, relid, name) {
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot alter system column \"{name}\""
        )));
    }
    Ok(())
}

/// The system column name check of CheckAttributeNamesTypes and
/// check_for_column_name_collision (tablecmds.c).
pub(crate) fn check_system_column_name(name: &str) -> Result<(), DdlError> {
    if crate::pg_catalog::SYSTEM_COLUMNS
        .iter()
        .any(|(n, ..)| *n == name)
    {
        return Err(DdlError::DuplicateObject(format!(
            "column name \"{name}\" conflicts with a system column name"
        )));
    }
    Ok(())
}

/// The `OPTIONS (...)` list of an ALTER TABLE subcommand.
fn generic_options_of(cmd: &AlterTableCmd) -> &[Option<typedpg_pg_query::ast::Node>] {
    match cmd.def.as_ref() {
        Some(ast::Node::List(l)) => &l.items,
        _ => &[],
    }
}

/// ATExecAlterColumnGenericOptions: the column is looked up (a system
/// column can't be altered) before its options are transformed.
fn alter_column_generic_options(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    colname: &str,
    options: &[Option<typedpg_pg_query::ast::Node>],
) -> Result<(), DdlError> {
    if options.is_empty() {
        return Ok(());
    }
    let Some(attnum) = interp.attribute_by_name(relid, colname).map(|a| a.attnum) else {
        check_not_system_column(interp, relid, colname)?;
        return Err(DdlError::Parse(column_not_found_msg(
            interp, relid, colname,
        )));
    };
    crate::ddl::fdw::apply_generic_options(
        interp,
        crate::ddl::fdw::OptionsOwner::Column(relid, attnum),
        options,
    )
}

/// transformColumnDefinition: a new column's `OPTIONS (...)` becomes an
/// `ALTER FOREIGN TABLE ... ALTER COLUMN ... OPTIONS` run after the
/// relation's creation, which RangeVarCallbackForAlterRelation refuses for
/// anything but a foreign table.
pub(crate) fn column_generic_options_stmt(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    colname: &str,
    options: &[Option<typedpg_pg_query::ast::Node>],
) -> Result<(), DdlError> {
    if options.is_empty() {
        return Ok(());
    }
    if interp.pg_class.get(&relid).map(|c| c.relkind) != Some(RelKind::ForeignTable) {
        return Err(DdlError::UnsupportedDdl(format!(
            "\"{}\" is not a foreign table",
            relname_of(interp, relid)
        )));
    }
    alter_column_generic_options(interp, relid, colname, options)
}

/// `CREATE TABLE`, with its columns' generic options, which only a
/// foreign table takes (transformColumnDefinition).
pub fn create_plain_table(interp: &mut PgCatalog, stmt: &CreateStmt) -> Result<(), DdlError> {
    let existed = stmt.relation.as_ref().and_then(|rv| {
        let (schema, name) = range_var_names(rv, interp);
        interp
            .namespace_oid(&schema)
            .and_then(|ns| interp.class_by_qname.get(&(ns, name)).copied())
    });
    create_table(interp, stmt)?;
    if existed.is_some() {
        return Ok(());
    }
    let Some(rv) = stmt.relation.as_ref() else {
        return Ok(());
    };
    let (schema, name) = range_var_names(rv, interp);
    let Some(relid) = interp
        .namespace_oid(&schema)
        .and_then(|ns| interp.class_by_qname.get(&(ns, name)).copied())
    else {
        return Ok(());
    };
    for elt in &stmt.table_elts {
        if let Some(ast::Node::ColumnDef(cd)) = elt.as_ref() {
            column_generic_options_stmt(interp, relid, &cd.colname, &cd.fdwoptions)?;
        }
    }
    Ok(())
}

/// `CREATE FOREIGN TABLE name (...) SERVER s`: a relation like a table
/// (columns, NOT NULL, defaults, inheritance) with relkind 'f'. The rows live
/// elsewhere; the server and options don't affect typing.
pub fn create_foreign_table(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::CreateForeignTableStmt,
) -> Result<(), DdlError> {
    let base = &stmt.base_stmt;
    let existed = base.relation.as_ref().and_then(|rv| {
        let (schema, name) = range_var_names(rv, interp);
        interp
            .namespace_oid(&schema)
            .and_then(|ns| interp.class_by_qname.get(&(ns, name)).copied())
    });
    // transformCreateStmt, element by element — once IF NOT EXISTS didn't
    // skip the statement.
    let skipped = existed.is_some() && base.if_not_exists;
    for elt in base.table_elts.iter().filter(|_| !skipped) {
        match elt.as_ref() {
            Some(ast::Node::Constraint(c)) => check_foreign_table_constraint(c)?,
            Some(ast::Node::ColumnDef(cd)) => {
                for c in &cd.constraints {
                    if let Some(ast::Node::Constraint(c)) = c.as_ref() {
                        check_foreign_table_constraint(c)?;
                    }
                }
            }
            _ => {}
        }
    }
    create_table(interp, base)?;
    if existed.is_some() {
        return Ok(());
    }
    let Some(rv) = base.relation.as_ref() else {
        return Ok(());
    };
    let (schema, name) = range_var_names(rv, interp);
    let Some(oid) = interp
        .namespace_oid(&schema)
        .and_then(|ns| interp.class_by_qname.get(&(ns, name)).copied())
    else {
        return Ok(());
    };
    // DefineRelation, for a foreign partition: it takes none of its
    // parent's indexes — so none may be unique — nor its foreign keys
    // (CloneFkReferencing).
    if base.partbound.is_some()
        && let Some(parent) = interp
            .pg_inherits
            .iter()
            .find(|i| i.inhrelid == oid)
            .map(|i| i.inhparent)
    {
        let parent_name = relname_of(interp, parent);
        if interp
            .pg_index
            .values()
            .any(|i| i.indrelid == parent && i.indisunique)
        {
            return Err(DdlError::UnsupportedDdl(format!(
                "cannot create foreign partition of partitioned table \"{parent_name}\" (Table \
                 \"{parent_name}\" contains indexes that are unique.)"
            )));
        }
        if interp
            .pg_constraint
            .values()
            .any(|c| c.conrelid == parent && c.contype == ConType::ForeignKey)
        {
            return Err(DdlError::UnsupportedDdl(
                "foreign key constraints are not supported on foreign tables".into(),
            ));
        }
        for index in interp.remove_pg_indexes_of(oid) {
            interp.index_parents.remove(&index);
            interp.remove_pg_class(index);
        }
    }
    // CreateForeignTable: GetForeignServerByName.
    crate::ddl::fdw::check_server(interp, &stmt.servername)?;
    if let Some(class) = interp.pg_class.get_mut(&oid) {
        class.relkind = RelKind::ForeignTable;
    }
    interp
        .foreign_data
        .table_servers
        .insert(oid, stmt.servername.clone());
    // The table's generic options, then (transformColumnDefinition's
    // ALTER FOREIGN TABLE ... ALTER COLUMN ... OPTIONS, run after the
    // creation) its columns'.
    crate::ddl::fdw::apply_generic_options(
        interp,
        crate::ddl::fdw::OptionsOwner::ForeignTable(oid),
        &stmt.options,
    )?;
    for elt in &base.table_elts {
        if let Some(ast::Node::ColumnDef(cd)) = elt.as_ref() {
            alter_column_generic_options(interp, oid, &cd.colname, &cd.fdwoptions)?;
        }
    }
    Ok(())
}

/// Parsed column definition shared between `CREATE TABLE` and `ALTER TABLE`.
#[derive(Clone)]
struct ParsedColumn {
    name: String,
    type_oid: PgTypeOid,
    typmod: Option<i32>,
    not_null: bool,
    has_default: bool,
    /// `GENERATED ALWAYS AS (expr) {STORED | VIRTUAL}` (`attgenerated`).
    generated: Option<AttGenerated>,
    identity: Option<AttIdentity>,
    collation: Option<crate::oid::PgCollationOid>,
    /// The analyzer doesn't know the collation PG gives the column: it is
    /// inherited or copied from one in `PgCatalog::uncertain_collations`.
    uncertain_collation: bool,
    /// The definition's compression method name, as MergeAttributes
    /// compares them: a COMPRESSION clause's (`default` included), or a
    /// parent's / LIKE source's method.
    compression: Option<String>,
    /// The definition's storage mode, as MergeAttributes compares them
    /// (`ColumnDef.storage`): a parent's `attstorage` (its type's default
    /// included), or a LIKE ... INCLUDING STORAGE source's. A local
    /// definition's STORAGE clause is apart from it: it only applies when
    /// nothing set this.
    storage: Option<TypStorage>,
    /// Implicit sequence the column owns: `Auto` for serial columns,
    /// `Internal` for identity columns.
    owned_sequence: Option<crate::pg_catalog::DepType>,
    /// The identity's sequence options (`GENERATED ... AS IDENTITY (...)`).
    identity_options: Vec<Option<typedpg_pg_query::ast::Node>>,
    /// The implicit sequence is of the column's type (generateSerialExtraStmts
    /// given it); `false` for a LIKE copy's identity, whose CREATE SEQUENCE
    /// names no type: it is a bigint one.
    sequence_of_column_type: bool,
    /// The column has a local NOT NULL (explicit, PRIMARY KEY, serial,
    /// identity) — PG 18 records it as a local not-null constraint.
    nn_local: bool,
    /// Explicit name of that local constraint (`CONSTRAINT x NOT NULL`).
    nn_name: Option<String>,
    /// That local constraint is `NO INHERIT` (`connoinherit`).
    nn_no_inherit: bool,
    /// Parents contributing a not-null constraint, and the first one's name
    /// (the name an inherited-only constraint keeps).
    nn_inhcount: i16,
    nn_inh_name: Option<String>,
    /// `attislocal` / `attinhcount`.
    is_local: bool,
    inhcount: i16,
    /// The definition writes a DEFAULT or generation expression of its own
    /// (`raw_default`), which overrides an inherited one.
    local_default: bool,
    /// The canonical text of the default / generation expression inherited
    /// from the parents, and whether two parents disagree on it
    /// (MergeAttributes' `bogus_marker`).
    inherited_default: Option<check_inherit::StoredExpr>,
    bogus_default: bool,
}

// ─── ALTER TABLE ────────────────────────────────────────────────────────────

pub fn alter_table(interp: &mut PgCatalog, stmt: &AlterTableStmt) -> Result<(), DdlError> {
    let recurse = stmt.relation.as_ref().is_none_or(|rv| rv.inh);
    let rv = stmt
        .relation
        .as_ref()
        .ok_or_else(|| DdlError::Parse("ALTER TABLE without relation".into()))?;

    let class_oid = match super::util::lookup_relation(interp, rv) {
        Ok((_, oid)) => oid,
        Err(_) if stmt.missing_ok => return Ok(()),
        Err(e) => return Err(e),
    };
    // RangeVarCallbackForAlterRelation: no system catalog; ALTER TABLE
    // doesn't reach a composite type, and ALTER TYPE only reaches one.
    crate::ddl::util::check_not_system_class(interp, class_oid)?;
    let relkind = interp.pg_class.get(&class_oid).map(|c| c.relkind);
    super::indexes::check_alter_relation_kind(stmt.objtype, relkind, &rv.relname)?;
    let via_alter_type = stmt.objtype == typedpg_pg_query::ast::ObjectType::ObjectType;
    if !via_alter_type && relkind == Some(RelKind::CompositeType) {
        return Err(DdlError::Parse(format!(
            "\"{}\" is a composite type",
            rv.relname
        )));
    }
    if via_alter_type && relkind != Some(RelKind::CompositeType) {
        return Err(DdlError::Parse(format!(
            "\"{}\" is not a composite type",
            rv.relname
        )));
    }
    // Any ALTER TABLE may give the relation, its inheritors and (ALTER TYPE
    // ... CASCADE) the typed tables new storage — a rewrite, SET TABLESPACE,
    // SET ACCESS METHOD — which COPY FREEZE then takes; not tracked finer.
    let mut altered = super::tables::inherit::all_inheritors(interp, class_oid);
    if via_alter_type {
        altered.extend(interp.typed_tables.keys().copied());
    }
    interp.tables_with_new_relfilenode.extend(altered);

    // ATPrepSetTableSpace: one new tablespace per relation.
    let set_tablespaces = stmt
        .cmds
        .iter()
        .filter(|n| {
            matches!(n.as_ref(), Some(ast::Node::AlterTableCmd(c))
                if c.subtype == AlterTableType::AtSetTableSpace)
        })
        .count();
    if set_tablespaces > 1 {
        return Err(DdlError::Parse(
            "cannot have multiple SET TABLESPACE subcommands".into(),
        ));
    }
    // ATPrepCmd: the persistence changes once per statement (a SET LOGGED
    // / UNLOGGED to the current persistence changes nothing).
    let mut persistence = current_persistence(interp, class_oid);
    let mut persistence_changed = false;
    for cmd_node in &stmt.cmds {
        let Some(ast::Node::AlterTableCmd(cmd)) = cmd_node.as_ref() else {
            continue;
        };
        let target = match cmd.subtype {
            AlterTableType::AtSetLogged => 'p',
            AlterTableType::AtSetUnLogged => 'u',
            _ => continue,
        };
        if persistence_changed {
            return Err(DdlError::Parse(
                "cannot change persistence setting twice".into(),
            ));
        }
        if persistence != 't' && persistence != target {
            persistence_changed = true;
            persistence = target;
        }
    }
    // The TOAST tables the earlier statements made: SET (toast.*) reads
    // them, and a column this statement drops or retypes keeps one.
    toast::note_toast_tables(interp);
    // ATController: the subcommands run pass by pass (AlterTablePass), in
    // statement order within a pass — DROPs before ALTER TYPE before ADD
    // COLUMN before the constraints.
    let mut cmds: Vec<&AlterTableCmd> = stmt
        .cmds
        .iter()
        .filter_map(|n| match n.as_ref() {
            Some(ast::Node::AlterTableCmd(cmd)) => Some(&**cmd),
            _ => None,
        })
        .collect();
    // ATPrepCmd: every ALTER COLUMN TYPE transforms its USING expression in
    // the prep phase, in statement order, against the table as it is
    // before any pass executes.
    for cmd in &cmds {
        if cmd.subtype == AlterTableType::AtAlterColumnType {
            columns::prep_alter_column_using(interp, class_oid, cmd)?;
        }
    }
    cmds.sort_by_key(|cmd| alter_table_pass(cmd));
    // ATExecAlterColumnType: a column's type changes once per statement.
    let mut retyped: Vec<String> = Vec::new();
    // The ALTER TYPE pass: its subcommands' dependents are rebuilt together
    // once it ends.
    let mut batch: Option<columns::RetypeBatch> = None;
    for cmd in cmds {
        let rec = inherit::Recursion {
            recurse,
            recursing: false,
        };
        let retype = cmd.subtype == AlterTableType::AtAlterColumnType;
        if retype && batch.is_none() {
            batch = Some(columns::RetypeBatch::begin());
        }
        if !retype && let Some(b) = batch.take() {
            b.finish(interp)?;
        }
        let before = interp
            .attribute_by_name(class_oid, &cmd.name)
            .map(|a| (a.atttypid, a.atttypmod));
        if retype && retyped.contains(&cmd.name) {
            return Err(DdlError::UnsupportedDdl(format!(
                "cannot alter type of column \"{}\" twice",
                cmd.name
            )));
        }
        apply_alter_cmd(interp, class_oid, cmd, rec)?;
        if retype
            && interp
                .attribute_by_name(class_oid, &cmd.name)
                .map(|a| (a.atttypid, a.atttypmod))
                != before
        {
            retyped.push(cmd.name.clone());
        }
    }
    if let Some(b) = batch {
        b.finish(interp)?;
    }

    Ok(())
}

/// ATPrepCmd's `pass` for a subcommand (AlterTablePass, tablecmds.c).
/// transformAlterTableStmt turns an index-backed ADD CONSTRAINT into an
/// ADD INDEX.
/// `ALTER TABLE ... OWNER TO` (`ATExecChangeOwner`): the new owner must be a
/// role, and a plain index's ownership is its table's (skipped, as PG warns);
/// the relation's row type, indexes and owned sequences follow it.
fn change_relation_owner(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &typedpg_pg_query::ast::AlterTableCmd,
) -> Result<(), DdlError> {
    let Some(spec) = cmd.newowner.as_ref() else {
        return Ok(());
    };
    let new_owner = super::roles::resolve_role_spec(interp, spec)?;
    if matches!(
        interp.pg_class.get(&relid).map(|c| c.relkind),
        Some(RelKind::Index)
    ) {
        return Ok(());
    }
    // ATExecChangeOwner: an owned sequence's owner can't change by itself.
    super::sequences::check_sequence_owner_change(interp, relid, new_owner)?;
    super::acl::change_relation_owner(interp, relid, new_owner);
    Ok(())
}

fn alter_table_pass(cmd: &AlterTableCmd) -> u8 {
    use AlterTableType as At;
    const DROP: u8 = 0;
    const ALTER_TYPE: u8 = 1;
    const ADD_COL: u8 = 2;
    const SET_EXPRESSION: u8 = 3;
    const ADD_CONSTR: u8 = 6;
    const COL_ATTRS: u8 = 7;
    const ADD_INDEXCONSTR: u8 = 8;
    const ADD_INDEX: u8 = 9;
    const ADD_OTHERCONSTR: u8 = 10;
    const MISC: u8 = 11;
    match cmd.subtype {
        At::AtDropColumn
        | At::AtDropNotNull
        | At::AtDropExpression
        | At::AtDropIdentity
        | At::AtDropConstraint => DROP,
        At::AtColumnDefault if cmd.def.is_none() => DROP,
        At::AtAlterColumnType => ALTER_TYPE,
        At::AtAddColumn | At::AtAddColumnToView => ADD_COL,
        At::AtSetExpression => SET_EXPRESSION,
        At::AtAddConstraint => match cmd.def.as_ref() {
            Some(ast::Node::Constraint(c))
                if !c.indexname.is_empty()
                    && matches!(
                        c.contype,
                        ConstrType::ConstrPrimary | ConstrType::ConstrUnique
                    ) =>
            {
                ADD_INDEXCONSTR
            }
            Some(ast::Node::Constraint(c))
                if matches!(
                    c.contype,
                    ConstrType::ConstrPrimary
                        | ConstrType::ConstrUnique
                        | ConstrType::ConstrExclusion
                ) =>
            {
                ADD_INDEX
            }
            _ => ADD_CONSTR,
        },
        At::AtSetNotNull => COL_ATTRS,
        At::AtColumnDefault | At::AtAddIdentity => ADD_OTHERCONSTR,
        _ => MISC,
    }
}

fn apply_alter_cmd(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
) -> Result<(), DdlError> {
    let subtype = cmd.subtype;
    check_alter_target(interp, relid, subtype)?;
    let mut typed_dependents = Vec::new();
    if !rec.recursing {
        typed::check_typed_table_cmd(interp, relid, subtype)?;
        // ATTypedTableRecursion: ALTER TYPE of a composite reaches its
        // typed tables only with CASCADE.
        if matches!(
            subtype,
            AlterTableType::AtAddColumn
                | AlterTableType::AtDropColumn
                | AlterTableType::AtAlterColumnType
        ) {
            let cascade = cmd.behavior == DropBehavior::DropCascade;
            typed_dependents = typed::typed_table_dependents(interp, relid, cascade)?;
        }
    }
    // A change to the hierarchy, or to what holds across it, changes the
    // rows a scan of the tables above and below `relid` returns: a new or
    // detached partition or child, a child's column losing its NOT NULL, a
    // constraint dropped from every table that inherited it. The views of
    // each of those tables, before and after, are derived again.
    let hierarchy_before = matches!(
        subtype,
        AlterTableType::AtAttachPartition
            | AlterTableType::AtDetachPartition
            | AlterTableType::AtDetachPartitionFinalize
            | AlterTableType::AtAddInherit
            | AlterTableType::AtDropInherit
            | AlterTableType::AtDropNotNull
            | AlterTableType::AtDropConstraint
    )
    .then(|| crate::ddl::views::hierarchy_of(interp, relid));
    apply_alter_subtype(interp, relid, cmd, rec, subtype)?;
    if let Some(mut tables) = hierarchy_before {
        for t in crate::ddl::views::hierarchy_of(interp, relid) {
            if !tables.contains(&t) {
                tables.push(t);
            }
        }
        crate::ddl::views::refresh_hierarchy_view_nullability(interp, tables, true);
    }
    // A view's nullability may rest on what this relaxes — a foreign key, a
    // CHECK, a referenced table's rows all being visible, its triggers
    // enforcing a foreign key: derive it again.
    if matches!(
        subtype,
        AlterTableType::AtDropConstraint
            | AlterTableType::AtAlterConstraint
            | AlterTableType::AtEnableRowSecurity
            | AlterTableType::AtDisableTrigAll
    ) {
        crate::ddl::views::refresh_dependent_view_nullability(interp, relid, true);
    }
    for table in typed_dependents {
        let rec = inherit::Recursion {
            recurse: true,
            recursing: true,
        };
        apply_alter_subtype(interp, table, cmd, rec, subtype)?;
    }
    Ok(())
}

fn apply_alter_subtype(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: inherit::Recursion,
    subtype: AlterTableType,
) -> Result<(), DdlError> {
    match subtype {
        AlterTableType::AtAddColumn | AlterTableType::AtAddColumnToView => {
            add_column(interp, relid, cmd, rec)
        }
        AlterTableType::AtDropColumn => drop_column(interp, relid, cmd, rec),
        AlterTableType::AtSetNotNull => inherit::set_not_null(interp, relid, &cmd.name, rec),
        AlterTableType::AtDropNotNull => inherit::drop_not_null(interp, relid, &cmd.name, rec),
        AlterTableType::AtColumnDefault => set_default(interp, relid, cmd, rec),
        AlterTableType::AtAlterColumnType => alter_column_type(interp, relid, cmd, rec),
        AlterTableType::AtAddConstraint => {
            // DefineIndex, for a constraint's USING INDEX TABLESPACE.
            if let Some(ast::Node::Constraint(c)) = cmd.def.as_ref() {
                check_tablespace_placement(interp, &c.indexspace)?;
                // transformIndexConstraint takes a system column as found:
                // a PRIMARY KEY's not-null constraint on it is refused
                // first, else DefineIndex refuses the index.
                let is_pk = c.contype == ConstrType::ConstrPrimary;
                if (is_pk || c.contype == ConstrType::ConstrUnique)
                    && let Some(key) = c
                        .keys
                        .iter()
                        .chain(c.including.iter())
                        .filter_map(|n| super::util::node_string(n.as_ref()))
                        .find(|k| {
                            interp.attribute_by_name(relid, k).is_none()
                                && is_system_column_of(interp, relid, k)
                        })
                {
                    return Err(DdlError::UnsupportedDdl(if is_pk {
                        format!("cannot add not-null constraint on system column \"{key}\"")
                    } else {
                        "index creation on system columns is not supported".to_owned()
                    }));
                }
            }
            add_constraint(interp, relid, cmd, rec)
        }
        AlterTableType::AtDropConstraint => drop_constraint(interp, relid, cmd, rec),
        AlterTableType::AtAddIdentity => set_identity(interp, relid, cmd, rec),
        AlterTableType::AtSetIdentity => set_identity(interp, relid, cmd, rec),
        AlterTableType::AtDropIdentity => drop_identity(interp, relid, cmd, rec),
        AlterTableType::AtDropExpression => drop_expression(interp, relid, cmd, rec),
        AlterTableType::AtSetExpression => set_expression(interp, relid, cmd, rec),
        AlterTableType::AtSetStatistics
        | AlterTableType::AtSetStorage
        | AlterTableType::AtSetCompression
        | AlterTableType::AtSetOptions
        | AlterTableType::AtResetOptions => {
            column_options::alter_column_setting(interp, relid, cmd, subtype, rec)
        }
        // ATExecChangeOwner: an index follows its table — a plain one is
        // skipped with a WARNING, a partitioned one refused.
        AlterTableType::AtChangeOwner
            if interp.pg_class.get(&relid).map(|c| c.relkind)
                == Some(RelKind::PartitionedIndex) =>
        {
            Err(DdlError::UnsupportedDdl(format!(
                "cannot change owner of index \"{}\" (Change the ownership of the index's table \
                 instead.)",
                relname_of(interp, relid)
            )))
        }
        // ATExecChangeOwner: the relation (and what follows its owner), or a
        // plain index — which is skipped with a warning.
        AlterTableType::AtChangeOwner => change_relation_owner(interp, relid, cmd),
        AlterTableType::AtClusterOn => object_refs::cluster_on(interp, relid, cmd),
        AlterTableType::AtSetLogged | AlterTableType::AtSetUnLogged => {
            set_persistence(interp, relid, subtype == AlterTableType::AtSetLogged)
        }
        AlterTableType::AtSetAccessMethod if !cmd.name.is_empty() => {
            crate::ddl::opclass::check_table_am(interp, &cmd.name)
        }
        AlterTableType::AtSetRelOptions
        | AlterTableType::AtResetRelOptions
        | AlterTableType::AtReplaceRelOptions => {
            set_reloptions(interp, relid, cmd, subtype)?;
            if matches!(
                interp.pg_class.get(&relid).map(|c| c.relkind),
                Some(RelKind::Table | RelKind::MaterializedView)
            ) && let Some(ast::Node::List(list)) = cmd.def.as_ref()
            {
                crate::ddl::reloptions::note_user_catalog_table(
                    interp,
                    relid,
                    &list.items,
                    subtype == AlterTableType::AtReplaceRelOptions,
                    subtype == AlterTableType::AtResetRelOptions,
                );
            }
            if interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::View)
                && let Some(ast::Node::List(list)) = cmd.def.as_ref()
            {
                crate::ddl::views::set_security_barrier(
                    interp,
                    relid,
                    &list.items,
                    subtype == AlterTableType::AtReplaceRelOptions,
                    subtype == AlterTableType::AtResetRelOptions,
                );
            }
            Ok(())
        }
        AlterTableType::AtDropCluster => {
            object_refs::check_markable_clustered(interp, relid)?;
            interp.clustered_indexes.remove(&relid);
            Ok(())
        }
        AlterTableType::AtSetTableSpace => check_tablespace_placement(interp, &cmd.name),
        AlterTableType::AtAddOf => typed::add_of(interp, relid, cmd),
        AlterTableType::AtGenericOptions => crate::ddl::fdw::apply_generic_options(
            interp,
            crate::ddl::fdw::OptionsOwner::ForeignTable(relid),
            generic_options_of(cmd),
        ),
        AlterTableType::AtAlterColumnGenericOptions => {
            alter_column_generic_options(interp, relid, &cmd.name, generic_options_of(cmd))
        }
        AlterTableType::AtAddInherit => inherit_cmd::add_inherit(interp, relid, cmd),
        AlterTableType::AtDropInherit => inherit_cmd::drop_inherit(interp, relid, cmd),
        AlterTableType::AtAttachPartition if partidx::is_partitioned_index(interp, relid) => {
            // transformPartitionCmd: a partition bound (ALTER TABLE's
            // ATTACH PARTITION ... FOR VALUES) is a partitioned table's.
            if let Some(ast::Node::PartitionCmd(pc)) = cmd.def.as_ref()
                && pc.bound.is_some()
            {
                return Err(DdlError::Parse(format!(
                    "\"{}\" is not a partitioned table",
                    relname_of(interp, relid)
                )));
            }
            partidx::attach_partition_index(interp, relid, cmd)
        }
        AlterTableType::AtAttachPartition => inherit_cmd::attach_partition(interp, relid, cmd),
        AlterTableType::AtDetachPartition => inherit_cmd::detach_partition(interp, relid, cmd),
        AlterTableType::AtDetachPartitionFinalize => {
            inherit_cmd::detach_partition_finalize(interp, relid, cmd)
        }
        AlterTableType::AtDropOf => typed::drop_of(interp, relid),
        AlterTableType::AtReplicaIdentity => object_refs::replica_identity(interp, relid, cmd),
        AlterTableType::AtAlterConstraint => object_refs::alter_constraint(interp, relid, cmd, rec),
        AlterTableType::AtValidateConstraint => {
            object_refs::validate_constraint(interp, relid, cmd, rec)
        }
        AlterTableType::AtEnableRule | AlterTableType::AtEnableAlwaysRule => {
            crate::ddl::rules::set_rule_enabled(interp, relid, &cmd.name, true)
        }
        AlterTableType::AtEnableReplicaRule | AlterTableType::AtDisableRule => {
            crate::ddl::rules::set_rule_enabled(interp, relid, &cmd.name, false)
        }
        AlterTableType::AtEnableRowSecurity => {
            interp.row_security.insert(relid);
            Ok(())
        }
        AlterTableType::AtDisableRowSecurity => {
            interp.row_security.remove(&relid);
            Ok(())
        }
        AlterTableType::AtForceRowSecurity => {
            interp.force_row_security.insert(relid);
            Ok(())
        }
        AlterTableType::AtNoForceRowSecurity => {
            interp.force_row_security.remove(&relid);
            Ok(())
        }
        // EnableDisableTrigger recurses into a partitioned table's
        // partitions (unless ONLY), whose triggers enforce its foreign
        // keys for their rows.
        AlterTableType::AtDisableTrigAll | AlterTableType::AtEnableTrigAll => {
            let partitioned = interp
                .pg_class
                .get(&relid)
                .is_some_and(|c| c.relkind == RelKind::Partitioned);
            let targets = if rec.recurse && partitioned {
                inherit::all_inheritors(interp, relid)
            } else {
                vec![relid]
            };
            for rel in targets {
                if subtype == AlterTableType::AtDisableTrigAll {
                    interp.ri_triggers_ever_disabled.insert(rel);
                    crate::ddl::triggers::set_all_triggers_state(
                        interp,
                        rel,
                        crate::ddl::triggers::TriggerState::Disabled,
                    );
                } else {
                    crate::ddl::triggers::set_all_triggers_state(
                        interp,
                        rel,
                        crate::ddl::triggers::TriggerState::Origin,
                    );
                }
            }
            Ok(())
        }
        // ENABLE / DISABLE TRIGGER USER: the ones the migrations created
        // (every trigger the analyzer models).
        AlterTableType::AtDisableTrigUser | AlterTableType::AtEnableTrigUser => {
            let partitioned = interp
                .pg_class
                .get(&relid)
                .is_some_and(|c| c.relkind == RelKind::Partitioned);
            let targets = if rec.recurse && partitioned {
                inherit::all_inheritors(interp, relid)
            } else {
                vec![relid]
            };
            for rel in targets {
                crate::ddl::triggers::set_all_triggers_state(
                    interp,
                    rel,
                    if subtype == AlterTableType::AtDisableTrigUser {
                        crate::ddl::triggers::TriggerState::Disabled
                    } else {
                        crate::ddl::triggers::TriggerState::Origin
                    },
                );
            }
            Ok(())
        }
        AlterTableType::AtEnableTrig
        | AlterTableType::AtEnableAlwaysTrig
        | AlterTableType::AtEnableReplicaTrig
        | AlterTableType::AtDisableTrig => {
            object_refs::enable_disable_trigger(interp, relid, cmd, rec.recurse)
        }
        // Other subtypes are no-ops for schema analysis.
        _ => Ok(()),
    }
}

/// `relpersistence`: a relation of the temporary schema is temporary.
fn current_persistence(interp: &PgCatalog, relid: PgClassOid) -> char {
    if super::util::is_temp_relation(interp, relid) {
        't'
    } else {
        constraints::persistence(interp, relid)
    }
}

/// `ALTER TABLE ... SET LOGGED / UNLOGGED` (ATPrepChangePersistence): a
/// temporary relation's persistence can't change, setting the current one
/// is a no-op, a table listed in a publication can't become unlogged, a
/// logged table may not reference an unlogged one, and a table referenced
/// by a logged one can't become unlogged.
fn set_persistence(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    to_logged: bool,
) -> Result<(), DdlError> {
    let relname = relname_of(interp, relid);
    match current_persistence(interp, relid) {
        't' => {
            return Err(DdlError::Parse(format!(
                "cannot change logged status of table \"{relname}\" because it is temporary"
            )));
        }
        'p' if to_logged => return Ok(()),
        'u' if !to_logged => return Ok(()),
        _ => {}
    }
    if !to_logged && crate::ddl::publications::relation_has_publication(interp, relid) {
        return Err(DdlError::Parse(format!(
            "cannot change table \"{relname}\" to unlogged because it is referenced by a \
             publication (Unlogged relations cannot be published or excluded via an EXCEPT \
             clause.)"
        )));
    }
    for con in interp.pg_constraint.values() {
        if con.contype != ConType::ForeignKey {
            continue;
        }
        let other = if to_logged {
            (con.conrelid == relid).then_some(con.confrelid).flatten()
        } else {
            (con.confrelid == Some(relid)).then_some(con.conrelid)
        };
        let Some(other) = other.filter(|o| *o != relid) else {
            continue;
        };
        let other_permanent = constraints::persistence(interp, other) == 'p';
        if to_logged && !other_permanent {
            return Err(DdlError::UnsupportedDdl(format!(
                "could not change table \"{relname}\" to logged because it references unlogged \
                 table \"{}\"",
                relname_of(interp, other)
            )));
        }
        if !to_logged && other_permanent {
            return Err(DdlError::UnsupportedDdl(format!(
                "could not change table \"{relname}\" to unlogged because it references logged \
                 table \"{}\"",
                relname_of(interp, other)
            )));
        }
    }
    // ATRewriteTables: the table's owned sequences (serial, identity, OWNED
    // BY) change persistence with it.
    let sequences = crate::ddl::sequences::owned_sequences(interp, relid, None);
    for rel in std::iter::once(relid).chain(sequences) {
        if to_logged {
            interp.relpersistence.remove(&rel);
        } else {
            interp.relpersistence.insert(rel, 'u');
        }
    }
    // ATRewriteTables: a new persistence is a rewrite.
    crate::ddl::indexes::table_rewritten(interp, relid);
    toast::heap_rewritten(interp, relid);
    Ok(())
}

/// `ALTER ... SET / RESET (storage parameters)` (ATExecSetRelOptions): the
/// options of the relation's kind.
fn set_reloptions(
    interp: &PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    subtype: AlterTableType,
) -> Result<(), DdlError> {
    use crate::ddl::reloptions::{IndexAm, RelOptKind};
    let Some(ast::Node::List(list)) = cmd.def.as_ref() else {
        return Ok(());
    };
    let kind = match interp.pg_class.get(&relid).map(|c| c.relkind) {
        Some(RelKind::Table | RelKind::MaterializedView) => RelOptKind::Heap,
        Some(RelKind::Partitioned) => RelOptKind::Partitioned,
        Some(RelKind::View) => RelOptKind::View,
        Some(RelKind::Index | RelKind::PartitionedIndex) => {
            let am = interp
                .index_access_methods
                .get(&relid)
                .map_or("btree", String::as_str);
            match IndexAm::from_name(am) {
                Some(am) => RelOptKind::Index(am),
                None => return Ok(()),
            }
        }
        _ => return Ok(()),
    };
    // ATExecSetRelOptions validates the `toast.` options only for a
    // relation that has a TOAST table.
    // (A view, an index or a partitioned table has none: it takes them
    // unchecked.)
    let items: Vec<Option<typedpg_pg_query::ast::Node>> =
        if kind == RelOptKind::Heap && interp.toast_tables.contains(&relid) {
            list.items.clone()
        } else {
            crate::ddl::reloptions::without_toast_options(&list.items)
        };
    crate::ddl::reloptions::check_reloptions(
        &items,
        kind,
        subtype == AlterTableType::AtResetRelOptions,
        false,
    )?;
    if kind == RelOptKind::View
        && subtype != AlterTableType::AtResetRelOptions
        && crate::ddl::views::sets_check_option(&list.items)
        && let Some(query) = crate::ddl::views::view_query(interp, relid)
    {
        crate::ddl::views::check_option_allowed(interp, &query)?;
    }
    Ok(())
}

/// `ATSimplePermissions` (tablecmds.c): which relation kinds each ALTER
/// TABLE subcommand applies to.
fn check_alter_target(
    interp: &PgCatalog,
    relid: PgClassOid,
    subtype: AlterTableType,
) -> Result<(), DdlError> {
    use AlterTableType as At;
    let Some(class) = interp.pg_class.get(&relid) else {
        return Ok(());
    };
    let table_like = matches!(
        class.relkind,
        RelKind::Table | RelKind::Partitioned | RelKind::ForeignTable
    );
    let (allowed, action) = match subtype {
        At::AtAddColumn => (
            table_like || class.relkind == RelKind::CompositeType,
            "ADD COLUMN",
        ),
        At::AtDropColumn => (
            table_like || class.relkind == RelKind::CompositeType,
            "DROP COLUMN",
        ),
        At::AtAlterColumnType => (
            table_like || class.relkind == RelKind::CompositeType,
            "ALTER COLUMN ... SET DATA TYPE",
        ),
        At::AtColumnDefault => (
            table_like || class.relkind == RelKind::View,
            "ALTER COLUMN ... SET DEFAULT",
        ),
        At::AtSetNotNull => (table_like, "ALTER COLUMN ... SET NOT NULL"),
        At::AtDropNotNull => (table_like, "ALTER COLUMN ... DROP NOT NULL"),
        At::AtSetExpression => (table_like, "ALTER COLUMN ... SET EXPRESSION"),
        At::AtDropExpression => (table_like, "ALTER COLUMN ... DROP EXPRESSION"),
        At::AtSetStatistics => (
            table_like
                || matches!(
                    class.relkind,
                    RelKind::MaterializedView | RelKind::Index | RelKind::PartitionedIndex
                ),
            "ALTER COLUMN ... SET STATISTICS",
        ),
        At::AtSetOptions => (
            table_like || class.relkind == RelKind::MaterializedView,
            "ALTER COLUMN ... SET",
        ),
        At::AtResetOptions => (
            table_like || class.relkind == RelKind::MaterializedView,
            "ALTER COLUMN ... RESET",
        ),
        At::AtSetStorage => (
            table_like || class.relkind == RelKind::MaterializedView,
            "ALTER COLUMN ... SET STORAGE",
        ),
        At::AtSetCompression => (
            matches!(
                class.relkind,
                RelKind::Table | RelKind::Partitioned | RelKind::MaterializedView
            ),
            "ALTER COLUMN ... SET COMPRESSION",
        ),
        At::AtAddConstraint => (table_like, "ADD CONSTRAINT"),
        At::AtGenericOptions => (class.relkind == RelKind::ForeignTable, "OPTIONS"),
        At::AtAlterColumnGenericOptions => (
            class.relkind == RelKind::ForeignTable,
            "ALTER COLUMN ... OPTIONS",
        ),
        At::AtAddOf => (
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned),
            "OF",
        ),
        At::AtSetAccessMethod => (
            matches!(
                class.relkind,
                RelKind::Table | RelKind::Partitioned | RelKind::MaterializedView
            ),
            "SET ACCESS METHOD",
        ),
        // PostgreSQL 19: ATT_TABLE | ATT_FOREIGN_TABLE.
        At::AtAddInherit => (
            matches!(class.relkind, RelKind::Table | RelKind::ForeignTable),
            "INHERIT",
        ),
        At::AtAttachPartition => (
            class.relkind == RelKind::Partitioned || partidx::is_partitioned_index(interp, relid),
            "ATTACH PARTITION",
        ),
        At::AtDetachPartition => (class.relkind == RelKind::Partitioned, "DETACH PARTITION"),
        At::AtDetachPartitionFinalize => (
            class.relkind == RelKind::Partitioned,
            "DETACH PARTITION ... FINALIZE",
        ),
        At::AtDropInherit => (
            matches!(class.relkind, RelKind::Table | RelKind::ForeignTable),
            "NO INHERIT",
        ),
        At::AtDropOf => (
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned),
            "NOT OF",
        ),
        At::AtDropConstraint => (table_like, "DROP CONSTRAINT"),
        At::AtSetTableSpace => (
            matches!(
                class.relkind,
                RelKind::Table
                    | RelKind::Partitioned
                    | RelKind::MaterializedView
                    | RelKind::Index
                    | RelKind::PartitionedIndex
            ),
            "SET TABLESPACE",
        ),
        At::AtSetLogged => (
            matches!(class.relkind, RelKind::Table | RelKind::Sequence),
            "SET LOGGED",
        ),
        At::AtSetUnLogged => (
            matches!(class.relkind, RelKind::Table | RelKind::Sequence),
            "SET UNLOGGED",
        ),
        // Row security is a table's (ATT_TABLE | ATT_PARTITIONED_TABLE).
        At::AtEnableRowSecurity => (
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned),
            "ENABLE ROW SECURITY",
        ),
        At::AtDisableRowSecurity => (
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned),
            "DISABLE ROW SECURITY",
        ),
        At::AtForceRowSecurity => (
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned),
            "FORCE ROW SECURITY",
        ),
        At::AtNoForceRowSecurity => (
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned),
            "NO FORCE ROW SECURITY",
        ),
        At::AtAddIdentity => (
            table_like || class.relkind == RelKind::View,
            "ALTER COLUMN ... ADD IDENTITY",
        ),
        At::AtSetIdentity => (
            table_like || class.relkind == RelKind::View,
            "ALTER COLUMN ... SET",
        ),
        At::AtDropIdentity => (
            table_like || class.relkind == RelKind::View,
            "ALTER COLUMN ... DROP IDENTITY",
        ),
        At::AtValidateConstraint => (table_like, "VALIDATE CONSTRAINT"),
        At::AtAlterConstraint => (
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned),
            "ALTER CONSTRAINT",
        ),
        // PostgreSQL 19: not a partitioned table's (ATT_TABLE | ATT_MATVIEW).
        At::AtClusterOn => (
            matches!(class.relkind, RelKind::Table | RelKind::MaterializedView),
            "CLUSTER ON",
        ),
        At::AtDropCluster => (
            matches!(class.relkind, RelKind::Table | RelKind::MaterializedView),
            "SET WITHOUT CLUSTER",
        ),
        At::AtDropOids => (table_like, "SET WITHOUT OIDS"),
        At::AtSetRelOptions | At::AtResetRelOptions | At::AtReplaceRelOptions => (
            matches!(
                class.relkind,
                RelKind::Table
                    | RelKind::Partitioned
                    | RelKind::View
                    | RelKind::MaterializedView
                    | RelKind::Index
            ),
            if subtype == At::AtResetRelOptions {
                "RESET"
            } else {
                "SET"
            },
        ),
        At::AtReplicaIdentity => (
            matches!(
                class.relkind,
                RelKind::Table | RelKind::Partitioned | RelKind::MaterializedView
            ),
            "REPLICA IDENTITY",
        ),
        // Triggers are a table's or a foreign table's; rules a table's.
        At::AtEnableTrig => (table_like, "ENABLE TRIGGER"),
        At::AtEnableAlwaysTrig => (table_like, "ENABLE ALWAYS TRIGGER"),
        At::AtEnableReplicaTrig => (table_like, "ENABLE REPLICA TRIGGER"),
        At::AtDisableTrig => (table_like, "DISABLE TRIGGER"),
        At::AtEnableTrigAll => (table_like, "ENABLE TRIGGER ALL"),
        At::AtDisableTrigAll => (table_like, "DISABLE TRIGGER ALL"),
        At::AtEnableTrigUser => (table_like, "ENABLE TRIGGER USER"),
        At::AtDisableTrigUser => (table_like, "DISABLE TRIGGER USER"),
        At::AtEnableRule => (
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned),
            "ENABLE RULE",
        ),
        At::AtEnableAlwaysRule => (
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned),
            "ENABLE ALWAYS RULE",
        ),
        At::AtEnableReplicaRule => (
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned),
            "ENABLE REPLICA RULE",
        ),
        At::AtDisableRule => (
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned),
            "DISABLE RULE",
        ),
        _ => (true, ""),
    };
    if allowed {
        return Ok(());
    }
    let kinds = match class.relkind {
        RelKind::Table => "tables",
        RelKind::ForeignTable => "foreign tables",
        RelKind::View => "views",
        RelKind::MaterializedView => "materialized views",
        RelKind::Sequence => "sequences",
        RelKind::Index => "indexes",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::Partitioned => "partitioned tables",
        RelKind::CompositeType => "composite types",
        _ => "this relation",
    };
    Err(DdlError::Parse(format!(
        "ALTER action {action} cannot be performed on relation \"{}\" \
         (This operation is not supported for {kinds}.)",
        class.relname
    )))
}

pub(crate) mod check_inherit;
mod column_options;
mod columns;
mod constraints;
pub(crate) mod foreign_keys;
mod generated;
pub(crate) use generated::{check_attribute_type, check_expression_type, generation_not_null};
pub(crate) mod inherit;
mod inherit_cmd;
mod merge;
mod object_refs;
pub(crate) mod toast;
pub(crate) use object_refs::{check_clusterable_index, check_clusterable_index_oid};
pub(crate) mod partbound;
pub(crate) mod partidx;
pub(crate) mod typed;

use columns::*;
pub(crate) use columns::{
    check_not_setof, column_collation, domain_has_constraints, drop_column, type_collation,
};
use constraints::*;
pub(crate) use constraints::{check_unique_covers_partition_key, fold_constraint_attrs};

/// [`columns::alter_type_rewrites`] for the lint crate (see
/// [`crate::pg_catalog::PgCatalog::column_type_rewrites`]).
#[cfg(any(test, feature = "internal"))]
pub(crate) fn alter_type_rewrites_for_lint(
    interp: &PgCatalog,
    attr: &PgAttribute,
    new_type: PgTypeOid,
    new_typmod: Option<i32>,
    using: Option<&typedpg_pg_query::ast::Node>,
) -> bool {
    columns::alter_type_rewrites(interp, attr, new_type, new_typmod, using)
}
