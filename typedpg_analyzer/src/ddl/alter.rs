//! `ALTER ... RENAME TO` and `ALTER ... SET SCHEMA` handlers.
//!
//! Cover the subset of `ALTER FUNCTION`, `ALTER AGGREGATE`, `ALTER PROCEDURE`,
//! `ALTER TABLE`, `ALTER TYPE`, and `ALTER DOMAIN` that changes the *identity*
//! of an object — every other attribute (STRICT, VOLATILE, owner, tablespace,
//! …) is irrelevant for static type analysis and remains a no-op.

use typedpg_pg_query::ast::{self, AlterObjectSchemaStmt, ObjectType, RenameStmt};

use super::DdlError;
use super::util::{node_string, resolve_type_name};
use super::views;
use crate::oid::{PgClassOid, PgNamespaceOid, PgProcOid, PgTypeOid};
use crate::pg_catalog::{PgCatalog, PgProc};

// ─── ALTER ... RENAME TO ────────────────────────────────────────────────────

pub fn rename(interp: &mut PgCatalog, stmt: &RenameStmt) -> Result<(), DdlError> {
    let rename_type = stmt.rename_type;

    match rename_type {
        ObjectType::ObjectTable
        | ObjectType::ObjectView
        | ObjectType::ObjectMatview
        | ObjectType::ObjectSequence
        | ObjectType::ObjectForeignTable
        | ObjectType::ObjectIndex => rename_relation(interp, stmt),
        ObjectType::ObjectFunction
        | ObjectType::ObjectProcedure
        | ObjectType::ObjectRoutine
        | ObjectType::ObjectAggregate => rename_function_like(interp, stmt, rename_type),
        ObjectType::ObjectType | ObjectType::ObjectDomain => rename_type_obj(interp, stmt),
        ObjectType::ObjectSchema => rename_schema(interp, stmt),
        ObjectType::ObjectRole => {
            crate::ddl::roles::rename_role(interp, &stmt.subname, &stmt.newname)
        }
        // RENAME ATTRIBUTE of a composite type is a column rename of its
        // relation.
        ObjectType::ObjectColumn | ObjectType::ObjectAttribute => rename_column(interp, stmt),
        ObjectType::ObjectTabconstraint => rename_constraint(interp, stmt),
        ObjectType::ObjectDomconstraint => rename_domain_constraint(interp, stmt),
        ObjectType::ObjectTrigger | ObjectType::ObjectPolicy | ObjectType::ObjectRule => {
            let relid = stmt
                .relation
                .as_ref()
                .and_then(|rv| crate::ddl::util::lookup_relation(interp, rv).ok())
                .map(|(_, oid)| oid);
            match rename_type {
                ObjectType::ObjectTrigger => crate::ddl::triggers::rename_trigger(interp, stmt)?,
                ObjectType::ObjectPolicy => crate::ddl::policies::rename_policy(interp, stmt)?,
                _ => crate::ddl::rules::rename_rule(interp, stmt)?,
            }
            if let Some(relid) = relid {
                use crate::ddl::coldeps::Dependent;
                let name = stmt.subname.clone();
                let old = match rename_type {
                    ObjectType::ObjectTrigger => Dependent::Trigger { relid, name },
                    ObjectType::ObjectPolicy => Dependent::Policy { relid, name },
                    _ => Dependent::Rule { relid, name },
                };
                crate::ddl::coldeps::rename(interp, &old, &stmt.newname);
            }
            Ok(())
        }
        ObjectType::ObjectStatisticExt => crate::ddl::statistics::rename_statistics(interp, stmt),
        ObjectType::ObjectFdw => crate::ddl::fdw::rename_foreign_object(interp, true, stmt),
        ObjectType::ObjectPublication => crate::ddl::publications::rename_publication(interp, stmt),
        ObjectType::ObjectLanguage => crate::ddl::languages::rename_language(interp, stmt),
        ObjectType::ObjectConversion => crate::ddl::conversions::rename_conversion(interp, stmt),
        ObjectType::ObjectCollation => crate::ddl::collations::rename_collation(interp, stmt),
        ObjectType::ObjectEventTrigger => {
            crate::ddl::event_triggers::rename_event_trigger(interp, stmt)
        }
        ObjectType::ObjectForeignServer => {
            crate::ddl::fdw::rename_foreign_object(interp, false, stmt)
        }
        ObjectType::ObjectSubscription => crate::ddl::cluster::rename_subscription(interp, stmt),
        ObjectType::ObjectTablespace => crate::ddl::cluster::rename_tablespace(interp, stmt),
        ObjectType::ObjectDatabase => crate::ddl::cluster::rename_database(interp, stmt),
        ObjectType::ObjectTsconfiguration
        | ObjectType::ObjectTsdictionary
        | ObjectType::ObjectTsparser
        | ObjectType::ObjectTstemplate => {
            crate::ddl::text_search::rename(interp, rename_type, stmt)
        }
        ObjectType::ObjectOpclass | ObjectType::ObjectOpfamily => match &stmt.object {
            object @ Some(_) => crate::ddl::opclass::rename_or_move_am_object(
                interp,
                rename_type == ObjectType::ObjectOpclass,
                object.as_ref(),
                Some(&stmt.newname),
                None,
            ),
            None => Ok(()),
        },
        _ => Ok(()),
    }
}

fn rename_constraint(interp: &mut PgCatalog, stmt: &RenameStmt) -> Result<(), DdlError> {
    let Some(rv) = stmt.relation.as_ref() else {
        return Ok(());
    };
    let (nsoid, class_oid) = match crate::ddl::util::lookup_relation(interp, rv) {
        Ok(found) => found,
        Err(_) if stmt.missing_ok => return Ok(()),
        Err(e) => return Err(e),
    };
    renameatt_check(interp, class_oid)?;
    let relname = rv.relname.clone();

    // PG (RENAME CONSTRAINT) emits `constraint "x" for table "t" does not
    // exist` (note "for table", not "of relation" — DROP CONSTRAINT uses the
    // latter wording, RENAME uses the former).
    let target_oid = interp
        .pg_constraint
        .values()
        .find(|c| c.conrelid == class_oid && c.conname == stmt.subname)
        .map(|c| c.oid);
    let Some(target_oid) = target_oid else {
        if stmt.missing_ok {
            return Ok(());
        }
        return Err(DdlError::DependencyError(format!(
            "constraint \"{}\" for table \"{relname}\" does not exist",
            stmt.subname,
        )));
    };

    let old_name = stmt.subname.clone();
    let is_index_backed = matches!(
        interp.pg_constraint.get(&target_oid).map(|c| c.contype),
        Some(
            crate::pg_catalog::ConType::PrimaryKey
                | crate::pg_catalog::ConType::Unique
                | crate::pg_catalog::ConType::Exclusion
        )
    );
    // An index-backed constraint renames its index first
    // (RenameRelationInternal), then RenameConstraintById.
    if is_index_backed {
        crate::ddl::util::check_relation_name_unused(interp, nsoid, &stmt.newname)?;
    }
    check_constraint_name_free(interp, class_oid, &stmt.newname, &relname)?;
    if interp.pg_constraint.get(&target_oid).map(|c| c.contype)
        == Some(crate::pg_catalog::ConType::Check)
    {
        return crate::ddl::tables::check_inherit::rename_check(
            interp,
            class_oid,
            &old_name,
            &stmt.newname,
            rv.inh,
        );
    }
    let is_pkey_or_unique = matches!(
        interp.pg_constraint.get(&target_oid).map(|c| c.contype),
        Some(
            crate::pg_catalog::ConType::PrimaryKey
                | crate::pg_catalog::ConType::Unique
                | crate::pg_catalog::ConType::Exclusion
        )
    );
    if let Some(row) = interp.pg_constraint.get_mut(&target_oid) {
        row.conname = stmt.newname.clone();
    }
    // The backing index for PK/UNIQUE/EXCLUDE shares its name with the constraint
    // (PG conflates them). Rename the pg_class entry so subsequent DROP
    // INDEX / SQL references find the index under its new name too.
    if is_pkey_or_unique
        && let Some(idx_oid) = interp.class_by_qname.get(&(nsoid, old_name)).copied()
        && matches!(
            interp.pg_class.get(&idx_oid).map(|c| c.relkind),
            Some(crate::pg_catalog::RelKind::Index | crate::pg_catalog::RelKind::PartitionedIndex)
        )
    {
        interp.rename_pg_class(idx_oid, stmt.newname.clone(), nsoid);
    }
    Ok(())
}

/// RenameConstraintById: the new name must be free among the relation's
/// constraints.
pub(crate) fn check_constraint_name_free(
    interp: &PgCatalog,
    relid: crate::oid::PgClassOid,
    name: &str,
    relname: &str,
) -> Result<(), DdlError> {
    if interp
        .pg_constraint
        .values()
        .any(|c| c.conrelid == relid && c.conname == name)
    {
        return Err(DdlError::DuplicateObject(format!(
            "constraint \"{name}\" for relation \"{relname}\" already exists"
        )));
    }
    Ok(())
}

/// `ALTER DOMAIN d RENAME CONSTRAINT old TO new` (get_domain_constraint_oid,
/// RenameConstraintById).
fn rename_domain_constraint(interp: &mut PgCatalog, stmt: &RenameStmt) -> Result<(), DdlError> {
    let Some(ast::Node::List(l)) = stmt.object.as_ref() else {
        return Ok(());
    };
    let tn = typedpg_pg_query::ast::TypeName {
        names: l.items.clone(),
        ..Default::default()
    };
    let type_oid = crate::ddl::util::lookup_type_name(&tn, interp)?;
    let domain = crate::ddl::util::format_type_for_message(interp, type_oid);
    let constraints = interp.domain_constraints.entry(type_oid).or_default();
    let Some(pos) = constraints.iter().position(|c| c.name == stmt.subname) else {
        return Err(DdlError::TypeNotFound(format!(
            "constraint \"{}\" for domain {domain} does not exist",
            stmt.subname
        )));
    };
    if constraints.iter().any(|c| c.name == stmt.newname) {
        return Err(DdlError::DuplicateObject(format!(
            "constraint \"{}\" for domain {domain} already exists",
            stmt.newname
        )));
    }
    constraints[pos].name = stmt.newname.clone();
    Ok(())
}

fn rename_relation(interp: &mut PgCatalog, stmt: &RenameStmt) -> Result<(), DdlError> {
    let Some(rv) = stmt.relation.as_ref() else {
        return Ok(());
    };
    let (schema_name, _) = crate::ddl::util::range_var_names(rv, interp);
    let found = crate::ddl::util::lookup_relation(interp, rv);
    let (nsoid, class_oid) = match found {
        Ok(found) => found,
        Err(_) if stmt.missing_ok => return Ok(()),
        Err(e) => return Err(e),
    };
    check_alter_relation_kind(interp, class_oid, stmt.rename_type, false)?;

    let old_name = rv.relname.clone();
    let new_name = stmt.newname.clone();
    // RenameRelationInternal: the new name must be free for the relation
    // and for its row type.
    crate::ddl::util::check_relation_name_unused(interp, nsoid, &new_name)?;

    let class = interp.pg_class.get(&class_oid).cloned();
    // A stored policy expression names its relations: follow the rename.
    crate::ddl::policies::rewrite_relation_refs(interp, class_oid, None, &new_name);
    // A stored `regclass` constant names it.
    crate::ddl::stored_exprs::follow_rename(interp, crate::ddl::stored_exprs::Renamed::Other);
    interp.rename_pg_class(class_oid, new_name.clone(), nsoid);
    // A renamed relation is no longer the seeded one of that name.
    interp.mark_relation_modified(class_oid);

    // The relation's row type (and its array) follow the rename
    // (RenameTypeInternal): an autogenerated array type named like the
    // relation moves aside.
    if let Some(type_oid) = class.as_ref().and_then(|c| c.reltype) {
        crate::ddl::types::rename_type_internal(interp, type_oid, &new_name, nsoid)?;
    }
    // Renaming a constraint's index renames the constraint too
    // (RenameRelationInternal → RenameConstraintById).
    if matches!(
        class.as_ref().map(|c| c.relkind),
        Some(crate::pg_catalog::RelKind::Index | crate::pg_catalog::RelKind::PartitionedIndex)
    ) && let Some(indrelid) = interp.pg_index.get(&class_oid).map(|i| i.indrelid)
    {
        for c in interp.pg_constraint.values_mut() {
            if c.conrelid == indrelid && c.conname == old_name {
                c.conname = new_name.clone();
            }
        }
    }

    views::rewrite_views_on_table_rename(interp, &schema_name, &old_name, &schema_name, &new_name);

    Ok(())
}

/// renameatt_check (tablecmds.c), from RangeVarCallbackForRenameAttribute
/// for RENAME COLUMN and RENAME CONSTRAINT alike: not a typed table, a
/// relation kind with columns, and no system catalog.
fn renameatt_check(interp: &PgCatalog, relid: PgClassOid) -> Result<(), DdlError> {
    use crate::pg_catalog::RelKind;
    if interp.typed_tables.contains_key(&relid) {
        return Err(DdlError::Parse(
            "cannot rename column of typed table".into(),
        ));
    }
    if let Some(class) = interp.pg_class.get(&relid)
        && matches!(class.relkind, RelKind::Sequence | RelKind::ToastTable)
    {
        return Err(DdlError::Parse(format!(
            "cannot rename columns of relation \"{}\" (This operation is not supported for \
             {}.)",
            class.relname,
            class.relkind.plural()
        )));
    }
    crate::ddl::util::check_not_system_class(interp, relid)
}

fn rename_column(interp: &mut PgCatalog, stmt: &RenameStmt) -> Result<(), DdlError> {
    let Some(rv) = stmt.relation.as_ref() else {
        return Ok(());
    };
    let relid = match crate::ddl::util::lookup_relation(interp, rv) {
        Ok((_, relid)) => relid,
        Err(_) if stmt.missing_ok => return Ok(()),
        Err(e) => return Err(e),
    };

    renameatt_check(interp, relid)?;
    if interp.pg_index.contains_key(&relid) {
        return rename_index_column(interp, relid, &stmt.subname, &stmt.newname, rv.inh, true);
    }
    let cascade = stmt.behavior == typedpg_pg_query::ast::DropBehavior::DropCascade;
    let typed = crate::ddl::tables::typed::typed_table_dependents(interp, relid, cascade)?;
    rename_column_in(interp, relid, &stmt.subname, &stmt.newname, rv.inh, 0)?;
    for table in typed {
        rename_column_in(interp, table, &stmt.subname, &stmt.newname, true, 0)?;
    }
    Ok(())
}

/// `renameatt_internal` (tablecmds.c): with recursion, every descendant is
/// renamed first — refused where the column also comes from a parent
/// outside the tree (`expected_parents`); without it, no child may have
/// the column. Then the column must exist, not be a system column, not be
/// inherited from elsewhere, and the new name must be free.
fn rename_column_in(
    interp: &mut PgCatalog,
    relid: crate::oid::PgClassOid,
    old: &str,
    new: &str,
    recurse: bool,
    expected_parents: i16,
) -> Result<(), DdlError> {
    let relname = interp
        .pg_class
        .get(&relid)
        .map(|c| c.relname.clone())
        .unwrap_or_default();
    if recurse {
        let tree = crate::ddl::tables::inherit::all_inheritors(interp, relid);
        for &child in &tree[1..] {
            let numparents = interp
                .pg_inherits
                .iter()
                .filter(|h| h.inhrelid == child && tree.contains(&h.inhparent))
                .count() as i16;
            rename_column_in(interp, child, old, new, false, numparents)?;
        }
    } else if expected_parents == 0
        && !crate::ddl::tables::inherit::children_of(interp, relid).is_empty()
    {
        return Err(DdlError::Parse(format!(
            "inherited column \"{old}\" must be renamed in child tables too"
        )));
    }
    let Some(attr) = interp.attribute_by_name(relid, old).cloned() else {
        if crate::pg_catalog::SYSTEM_COLUMNS
            .iter()
            .any(|(n, ..)| *n == old)
        {
            return Err(DdlError::UnsupportedDdl(format!(
                "cannot rename system column \"{old}\""
            )));
        }
        return Err(DdlError::Parse(format!("column \"{old}\" does not exist")));
    };
    if attr.attinhcount > expected_parents {
        return Err(DdlError::Parse(format!(
            "cannot rename inherited column \"{old}\""
        )));
    }
    // check_for_column_name_collision.
    if interp.attribute_by_name(relid, new).is_some() {
        return Err(DdlError::DuplicateObject(format!(
            "column \"{new}\" of relation \"{relname}\" already exists"
        )));
    }
    if crate::pg_catalog::SYSTEM_COLUMNS
        .iter()
        .any(|(n, ..)| *n == new)
    {
        return Err(DdlError::DuplicateObject(format!(
            "column name \"{new}\" conflicts with a system column name"
        )));
    }
    // The table's indexes keep their columns' names.
    super::indexes::freeze_index_attnames(interp, relid);
    // The expressions kept as written read the column by its new name
    // (PG's read it by attnum).
    super::stored_exprs::rename_column(interp, relid, old, new);
    // So do the rule actions writing the relation.
    super::rules::rename_action_columns(interp, relid, old, new);
    if let Some(attrs) = interp.pg_attribute.get_mut(&relid)
        && let Some(col) = attrs.iter_mut().find(|c| c.attname == old)
    {
        col.attname = new.to_owned();
    }
    // A renamed column is no longer the seeded one of that name.
    interp.mark_relation_modified(relid);
    views::rewrite_views_on_column_rename(interp, relid, old, new);
    Ok(())
}
/// `renameatt_internal` on an index: the column is the index's own (a
/// table column renamed later keeps it). A partitioned index's partitions
/// are its inheritors — each renamed first, with recursion; without it,
/// none may exist. Index columns are never inherited (`attinhcount` 0) and
/// have no system columns to collide with.
fn rename_index_column(
    interp: &mut PgCatalog,
    index: PgClassOid,
    old: &str,
    new: &str,
    recurse: bool,
    top: bool,
) -> Result<(), DdlError> {
    let children_of = |interp: &PgCatalog, parent: PgClassOid| {
        let mut children: Vec<PgClassOid> = interp
            .index_parents
            .iter()
            .filter(|&(_, &p)| p == parent)
            .map(|(&child, _)| child)
            .collect();
        children.sort();
        children
    };
    if recurse {
        // find_all_inheritors: every descendant, level by level.
        let mut tree = vec![index];
        let mut i = 0;
        while i < tree.len() {
            for child in children_of(interp, tree[i]) {
                if !tree.contains(&child) {
                    tree.push(child);
                }
            }
            i += 1;
        }
        for &child in &tree[1..] {
            rename_index_column(interp, child, old, new, false, false)?;
        }
    } else if top && !children_of(interp, index).is_empty() {
        return Err(DdlError::Parse(format!(
            "inherited column \"{old}\" must be renamed in child tables too"
        )));
    }
    let mut names = super::indexes::index_attnames(interp, index);
    let Some(position) = names.iter().position(|n| n == old) else {
        return Err(DdlError::Parse(format!("column \"{old}\" does not exist")));
    };
    // check_for_column_name_collision.
    if names.iter().any(|n| n == new) {
        let relname = interp
            .pg_class
            .get(&index)
            .map(|c| c.relname.clone())
            .unwrap_or_default();
        return Err(DdlError::DuplicateObject(format!(
            "column \"{new}\" of relation \"{relname}\" already exists"
        )));
    }
    super::indexes::pin_relcache_index_attnames(interp, index);
    names[position] = new.to_owned();
    interp.index_attnames.insert(index, names);
    Ok(())
}

fn rename_function_like(
    interp: &mut PgCatalog,
    stmt: &RenameStmt,
    expected: ObjectType,
) -> Result<(), DdlError> {
    crate::ddl::functions::rename_routine(interp, stmt, expected)
}

fn rename_type_obj(interp: &mut PgCatalog, stmt: &RenameStmt) -> Result<(), DdlError> {
    crate::ddl::types::rename_type(interp, stmt)
}

fn rename_schema(interp: &mut PgCatalog, stmt: &RenameStmt) -> Result<(), DdlError> {
    let old = &stmt.subname;
    let new = &stmt.newname;

    let Some(nsoid) = interp.namespace_oid(old) else {
        if stmt.missing_ok {
            return Ok(());
        }
        return Err(DdlError::DependencyError(super::schema_not_exist_message(
            old,
        )));
    };
    // RenameSchema.
    if interp.namespace_oid(new).is_some() {
        return Err(DdlError::DuplicateObject(format!(
            "schema \"{new}\" already exists"
        )));
    }
    crate::ddl::schema_stmt::check_schema_name(new)?;

    // The stored expressions naming what lives in it follow it.
    crate::ddl::stored_exprs::follow_rename(
        interp,
        crate::ddl::stored_exprs::Renamed::Schema {
            oid: nsoid,
            name: new,
        },
    );
    interp.rename_pg_namespace(nsoid, new.clone());
    // Stored policy expressions that name the schema follow it.
    crate::ddl::policies::rewrite_schema_refs(interp, nsoid, new);
    views::rewrite_views_on_schema_rename(interp, old, new);
    Ok(())
}

// ─── ALTER ... SET SCHEMA ───────────────────────────────────────────────────

pub fn set_schema(interp: &mut PgCatalog, stmt: &AlterObjectSchemaStmt) -> Result<(), DdlError> {
    let object_type = stmt.object_type;
    let new_schema = stmt.newschema.clone();
    // AlterTableNamespace looks the relation up before the new schema.
    if matches!(
        object_type,
        ObjectType::ObjectTable
            | ObjectType::ObjectView
            | ObjectType::ObjectMatview
            | ObjectType::ObjectForeignTable
            | ObjectType::ObjectSequence
    ) {
        return set_relation_schema(interp, stmt, object_type, &new_schema);
    }
    // The collation is looked up before the schema.
    if object_type == ObjectType::ObjectCollation {
        return crate::ddl::collations::set_collation_schema(interp, stmt);
    }
    // The object is looked up first, then the schema it moves to
    // (set_schema_target).
    match object_type {
        ObjectType::ObjectFunction
        | ObjectType::ObjectProcedure
        | ObjectType::ObjectRoutine
        | ObjectType::ObjectAggregate => {
            crate::ddl::functions::set_routine_schema(interp, stmt, &new_schema, object_type)
        }
        ObjectType::ObjectType | ObjectType::ObjectDomain => {
            crate::ddl::types::set_type_schema(interp, stmt, &new_schema)
        }
        ObjectType::ObjectExtension => match node_string(stmt.object.as_ref()) {
            Some(name) => {
                let name = name.to_owned();
                crate::ddl::extensions::set_extension_schema(interp, &name, &new_schema)
            }
            None => Ok(()),
        },
        ObjectType::ObjectTsconfiguration
        | ObjectType::ObjectTsdictionary
        | ObjectType::ObjectTsparser
        | ObjectType::ObjectTstemplate => {
            crate::ddl::text_search::set_schema(interp, object_type, stmt, &new_schema)
        }
        ObjectType::ObjectConversion => {
            crate::ddl::conversions::set_conversion_schema(interp, stmt)
        }
        ObjectType::ObjectStatisticExt => {
            crate::ddl::statistics::set_statistics_schema(interp, stmt)
        }
        // AlterObjectNamespace_oid: the operator keeps its name and operand
        // types, which must be free in the new schema.
        ObjectType::ObjectOperator => {
            if stmt.object.is_none() {
                return Ok(());
            }
            let Some(oid) = crate::ddl::drop::lookup_operator(interp, stmt.object.as_ref())? else {
                return Ok(());
            };
            let Some(op) = interp.pg_operator.get(&oid).cloned() else {
                return Ok(());
            };
            let Some(new_nsoid) =
                crate::ddl::util::set_schema_target(interp, op.oprnamespace, &new_schema)?
            else {
                return Ok(());
            };
            if interp.pg_operator.values().any(|o| {
                o.oprnamespace == new_nsoid
                    && o.oprname == op.oprname
                    && o.oprleft == op.oprleft
                    && o.oprright == op.oprright
            }) {
                return Err(DdlError::DuplicateObject(
                    "duplicate key value violates unique constraint \
                     \"pg_operator_oprname_l_r_n_index\""
                        .into(),
                ));
            }
            crate::ddl::stored_exprs::follow_rename(
                interp,
                crate::ddl::stored_exprs::Renamed::Operator {
                    oid,
                    schema: &new_schema,
                },
            );
            interp.move_pg_operator(oid, new_nsoid);
            crate::ddl::policies::rewrite_operator_refs(interp, oid, &new_schema);
            Ok(())
        }
        ObjectType::ObjectOpclass | ObjectType::ObjectOpfamily => match &stmt.object {
            object @ Some(_) => crate::ddl::opclass::rename_or_move_am_object(
                interp,
                object_type == ObjectType::ObjectOpclass,
                object.as_ref(),
                None,
                Some(&new_schema),
            ),
            None => Ok(()),
        },
        _ => Ok(()),
    }
}

/// RangeVarCallbackForAlterRelation (tablecmds.c): no system catalog, then
/// the relation kinds an `ALTER {TABLE | VIEW | ...}` may name, and those
/// SET SCHEMA can't move on their own.
fn check_alter_relation_kind(
    interp: &PgCatalog,
    relid: PgClassOid,
    object_type: ObjectType,
    set_schema: bool,
) -> Result<(), DdlError> {
    use crate::pg_catalog::RelKind;
    crate::ddl::util::check_not_system_class(interp, relid)?;
    let Some(class) = interp.pg_class.get(&relid) else {
        return Ok(());
    };
    let name = &class.relname;
    let wrong = |what: &str| Err(DdlError::Parse(format!("\"{name}\" is not {what}")));
    match (object_type, class.relkind) {
        (ObjectType::ObjectSequence, k) if k != RelKind::Sequence => return wrong("a sequence"),
        (ObjectType::ObjectView, k) if k != RelKind::View => return wrong("a view"),
        (ObjectType::ObjectMatview, k) if k != RelKind::MaterializedView => {
            return wrong("a materialized view");
        }
        (ObjectType::ObjectForeignTable, k) if k != RelKind::ForeignTable => {
            return wrong("a foreign table");
        }
        (_, RelKind::CompositeType) => {
            return Err(DdlError::Parse(format!(
                "\"{name}\" is a composite type (Use ALTER TYPE instead.)"
            )));
        }
        (_, RelKind::Index | RelKind::PartitionedIndex) if set_schema => {
            return Err(DdlError::Parse(format!(
                "cannot change schema of index \"{name}\" (Change the schema of the table \
                 instead.)"
            )));
        }
        _ => {}
    }
    Ok(())
}

/// sequenceIsOwned: the table whose column owns sequence `seq` (an auto or
/// internal dependency on the column: serial, identity, OWNED BY).
fn sequence_owner(interp: &PgCatalog, seq: PgClassOid) -> Option<PgClassOid> {
    use crate::pg_catalog::{DepType, PG_CLASS_RELID};
    let seq_obj = crate::oid::PgGenericOid::from_nonzero(seq.into_nonzero());
    interp
        .iter_pg_depend()
        .find(|d| {
            d.classid == PG_CLASS_RELID
                && d.objid == seq_obj
                && d.objsubid == 0
                && d.refclassid == PG_CLASS_RELID
                && d.refobjsubid > 0
                && matches!(d.deptype, DepType::Auto | DepType::Internal)
        })
        .and_then(|d| PgClassOid::new(d.refobjid.get()))
}

/// `ALTER TABLE ... SET SCHEMA` (AlterTableNamespace): the relation, its
/// row type, its indexes and the sequences it owns move to the schema,
/// whose names they may not clash with there. An owned sequence doesn't
/// move by itself, and nothing moves in to or out of the temporary or
/// TOAST schema.
fn set_relation_schema(
    interp: &mut PgCatalog,
    stmt: &AlterObjectSchemaStmt,
    object_type: ObjectType,
    new_schema: &str,
) -> Result<(), DdlError> {
    let Some(rv) = stmt.relation.as_ref() else {
        return Ok(());
    };
    let (old_nsoid, class_oid) = match crate::ddl::util::lookup_relation(interp, rv) {
        Ok(found) => found,
        Err(_) if stmt.missing_ok => return Ok(()),
        Err(e) => return Err(e),
    };
    check_alter_relation_kind(interp, class_oid, object_type, true)?;
    let Some(class) = interp.pg_class.get(&class_oid).cloned() else {
        return Ok(());
    };
    if class.relkind == crate::pg_catalog::RelKind::Sequence
        && let Some(table) = sequence_owner(interp, class_oid)
    {
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot move an owned sequence into another schema (Sequence \"{}\" is linked to \
             table \"{}\".)",
            class.relname,
            interp
                .pg_class
                .get(&table)
                .map(|c| c.relname.as_str())
                .unwrap_or("?")
        )));
    }
    // RangeVarGetAndCheckCreationNamespace, then CheckSetNamespace.
    let temp_target = new_schema == "pg_temp";
    let new_nsoid = if temp_target {
        None
    } else {
        Some(crate::ddl::util::existing_namespace(interp, new_schema)?)
    };
    if temp_target
        || interp.temp_namespace == Some(old_nsoid)
        || (new_nsoid.is_some() && new_nsoid == interp.temp_namespace)
    {
        return Err(DdlError::Parse(
            "cannot move objects into or out of temporary schemas".into(),
        ));
    }
    let Some(new_nsoid) = new_nsoid else {
        return Ok(());
    };
    let old_schema = interp
        .namespace_name(old_nsoid)
        .unwrap_or_default()
        .to_owned();
    if new_schema == "pg_toast" || old_schema == "pg_toast" {
        return Err(DdlError::Parse(
            "cannot move objects into or out of TOAST schema".into(),
        ));
    }
    if new_nsoid == old_nsoid {
        return Ok(());
    }

    // AlterTableNamespaceInternal: the relation, its row type (and its
    // array), its indexes, its sequences — each name must be free there.
    let mut indexes: Vec<PgClassOid> = interp
        .pg_index
        .values()
        .filter(|i| i.indrelid == class_oid)
        .map(|i| i.indexrelid)
        .collect();
    indexes.sort();
    let sequences = crate::ddl::sequences::owned_sequences(interp, class_oid, None);
    let relation_taken = |interp: &PgCatalog, relid: PgClassOid| -> Result<(), DdlError> {
        let Some(c) = interp.pg_class.get(&relid) else {
            return Ok(());
        };
        if interp
            .class_by_qname
            .contains_key(&(new_nsoid, c.relname.clone()))
        {
            return Err(DdlError::DuplicateObject(format!(
                "relation \"{}\" already exists in schema \"{new_schema}\"",
                c.relname
            )));
        }
        Ok(())
    };
    relation_taken(interp, class_oid)?;
    let row_types: Vec<crate::oid::PgTypeOid> = class
        .reltype
        .into_iter()
        .flat_map(|t| std::iter::once(t).chain(interp.array_type_of(t)))
        .collect();
    for &t in &row_types {
        if let Some(typ) = interp.pg_type.get(&t)
            && interp
                .type_by_qname
                .contains_key(&(new_nsoid, typ.typname.clone()))
        {
            return Err(DdlError::DuplicateObject(format!(
                "type \"{}\" already exists in schema \"{new_schema}\"",
                typ.typname
            )));
        }
    }
    for &rel in indexes.iter().chain(sequences.iter()) {
        relation_taken(interp, rel)?;
    }

    let name = class.relname.clone();
    // A stored policy expression names its relations: follow the move.
    crate::ddl::policies::rewrite_relation_refs(interp, class_oid, Some(new_schema), &name);
    crate::ddl::stored_exprs::follow_rename(interp, crate::ddl::stored_exprs::Renamed::Other);
    interp.rename_pg_class(class_oid, name.clone(), new_nsoid);
    for t in row_types {
        if let Some(typname) = interp.pg_type.get(&t).map(|t| t.typname.clone()) {
            interp.rename_pg_type(t, typname, new_nsoid);
        }
    }
    for rel in indexes.into_iter().chain(sequences) {
        if let Some(relname) = interp.pg_class.get(&rel).map(|c| c.relname.clone()) {
            interp.rename_pg_class(rel, relname, new_nsoid);
        }
    }

    views::rewrite_views_on_table_rename(interp, &old_schema, &name, new_schema, &name);
    Ok(())
}

// ─── Helpers ────────────────────────────────────────────────────────────────

/// Extract `(schema_opt, name, arg_oids)` from an `ObjectWithArgs` target.
pub(crate) fn extract_func_target(
    object: Option<&typedpg_pg_query::ast::Node>,
    interp: &PgCatalog,
) -> Option<(Option<String>, String, Vec<PgTypeOid>)> {
    let owa = match object? {
        ast::Node::ObjectWithArgs(owa) => owa,
        _ => return None,
    };

    let parts: Vec<&str> = owa
        .objname
        .iter()
        .filter_map(|n| node_string(n.as_ref()))
        .collect();
    let (schema, name) = match parts.as_slice() {
        [s, n] => (Some((*s).to_owned()), (*n).to_owned()),
        [n] => (None, (*n).to_owned()),
        _ => return None,
    };

    let arg_oids: Vec<PgTypeOid> = owa
        .objargs
        .iter()
        .filter_map(|n| {
            if let Some(ast::Node::TypeName(tn)) = n.as_ref() {
                resolve_type_name(tn, interp)
            } else {
                None
            }
        })
        .collect();

    Some((schema, name, arg_oids))
}

/// Resolve `(nspoid, oid)` of a `pg_proc` row matching `predicate`, walking
/// the search path when `schema` is `None`.
pub(crate) fn find_proc(
    snapshot: &PgCatalog,
    schema: Option<&str>,
    name: &str,
    matches: &dyn Fn(&PgProc) -> bool,
) -> Option<(PgNamespaceOid, PgProcOid)> {
    // FuncnameGetCandidates: the temporary schema only by its name.
    let candidate_schemas = snapshot.schemas_for_function_lookup(schema);
    for nsoid in candidate_schemas {
        if let Some(oids) = snapshot.proc_by_qname.get(&(nsoid, name.to_owned())) {
            for &oid in oids {
                if let Some(p) = snapshot.pg_proc.get(&oid)
                    && matches(p)
                {
                    return Some((nsoid, oid));
                }
            }
        }
    }
    None
}
