//! DROP statement handler.

use typedpg_pg_query::ast::{self, DropBehavior, DropStmt, ObjectType};

use super::DdlError;
use super::util::{extract_names, format_type_for_message, node_string, resolve_type_name};
use super::views;
use crate::oid::{PgCastOid, PgClassOid, PgNamespaceOid, PgOperatorOid, PgProcOid, PgTypeOid};
use crate::pg_catalog::{
    PG_CAST_RELID, PG_CLASS_RELID, PG_EXTENSION_RELID, PG_NAMESPACE_RELID, PG_OPERATOR_RELID,
    PG_PROC_RELID, PG_TYPE_RELID, PgCatalog, PgOperator, RelKind,
};
use crate::qualified_name::QualifiedName;

pub fn drop_objects(interp: &mut PgCatalog, stmt: &DropStmt) -> Result<(), DdlError> {
    // A TOAST table outlives the columns that needed it, which a CASCADE
    // can drop.
    super::tables::toast::note_toast_tables(interp);
    let obj_type = stmt.remove_type;
    let cascade = matches!(stmt.behavior, DropBehavior::DropCascade);
    if stmt.concurrent {
        super::indexes::check_drop_concurrently(interp, stmt)?;
    }

    // The relations one DROP names go together (performMultipleDeletions):
    // dependencies among them need no CASCADE.
    let named_relations: Vec<PgClassOid> = stmt
        .objects
        .iter()
        .filter_map(|obj_node| match obj_node.as_ref() {
            Some(ast::Node::List(list)) => {
                let (schema, name) = extract_names(&list.items, interp);
                let nsoid = interp.namespace_oid(&schema)?;
                interp.class_by_qname.get(&(nsoid, name)).copied()
            }
            _ => None,
        })
        .collect();
    // Every name is looked up before anything is deleted: a name repeated
    // (or two names of one object) is one target, and when several objects
    // are named a dependency blocks them together.
    let targets: Vec<Option<(i32, u32)>> = stmt
        .objects
        .iter()
        .map(|o| super::depend::drop_target_identity(interp, obj_type, o.as_ref()))
        .collect();
    let addresses = targets
        .iter()
        .flatten()
        .filter_map(|&(_, oid)| super::depend::ObjectAddress::of_drop_target(obj_type, oid))
        .collect();
    let result = super::depend::with_drop_targets(addresses, || {
        drop_each(interp, stmt, obj_type, cascade, &named_relations, &targets)
    });
    if targets.iter().flatten().count() > 1 {
        return result.map_err(super::depend::multiple_targets_message);
    }
    result
}

fn drop_each(
    interp: &mut PgCatalog,
    stmt: &DropStmt,
    obj_type: ObjectType,
    cascade: bool,
    named_relations: &[PgClassOid],
    targets: &[Option<(i32, u32)>],
) -> Result<(), DdlError> {
    for (i, obj_node) in stmt.objects.iter().enumerate() {
        if targets[i].is_some() && targets[..i].contains(&targets[i]) {
            continue;
        }
        // An earlier target took it along (`DROP TYPE e, e[]`: the array
        // is part of its element type): performMultipleDeletions deletes
        // them together.
        if let Some((_, oid)) = targets[i]
            && let Some(addr) = super::depend::ObjectAddress::of_drop_target(obj_type, oid)
            && !super::depend::object_exists(interp, addr)
        {
            continue;
        }
        match obj_type {
            ObjectType::ObjectTable
            | ObjectType::ObjectView
            | ObjectType::ObjectMatview
            | ObjectType::ObjectSequence
            | ObjectType::ObjectForeignTable => {
                drop_relation(
                    interp,
                    obj_node.as_ref(),
                    stmt.missing_ok,
                    cascade,
                    obj_type,
                    named_relations,
                )?;
            }
            ObjectType::ObjectType | ObjectType::ObjectDomain => {
                if obj_type == ObjectType::ObjectDomain
                    && let Some(ast::Node::TypeName(tn)) = obj_node.as_ref()
                {
                    // get_object_address_type: `"d[]" is not a domain`.
                    if let Ok(oid) = super::util::lookup_type_name(tn, interp)
                        && interp
                            .pg_type
                            .get(&oid)
                            .is_some_and(|t| t.typtype != crate::pg_catalog::TypType::Domain)
                    {
                        return Err(DdlError::UnsupportedDdl(format!(
                            "\"{}\" is not a domain",
                            super::util::type_name_to_string(tn)
                        )));
                    }
                }
                drop_type(interp, obj_node.as_ref(), stmt.missing_ok, cascade)?;
            }
            ObjectType::ObjectFunction
            | ObjectType::ObjectProcedure
            | ObjectType::ObjectRoutine => {
                drop_function(
                    interp,
                    obj_node.as_ref(),
                    stmt.missing_ok,
                    cascade,
                    obj_type,
                )?;
            }
            ObjectType::ObjectExtension => {
                drop_extension(interp, obj_node.as_ref(), stmt.missing_ok, cascade)?;
            }
            ObjectType::ObjectCast => {
                drop_cast(interp, obj_node.as_ref(), stmt.missing_ok, cascade)?;
            }
            ObjectType::ObjectCollation => {
                super::collations::drop_collation(
                    interp,
                    obj_node.as_ref(),
                    stmt.missing_ok,
                    cascade,
                )?;
            }
            ObjectType::ObjectOperator => {
                drop_operator(interp, obj_node.as_ref(), stmt.missing_ok, cascade)?;
            }
            ObjectType::ObjectAggregate => {
                drop_aggregate(interp, obj_node.as_ref(), stmt.missing_ok, cascade)?;
            }
            ObjectType::ObjectSchema => {
                drop_schema(interp, obj_node.as_ref(), stmt.missing_ok, cascade)?;
            }
            ObjectType::ObjectIndex => {
                drop_index(interp, obj_node.as_ref(), stmt.missing_ok, cascade)?;
            }
            ObjectType::ObjectTrigger => {
                super::triggers::drop_trigger(interp, obj_node.as_ref(), stmt.missing_ok)?;
            }
            ObjectType::ObjectPolicy => {
                super::policies::drop_policy(interp, obj_node.as_ref(), stmt.missing_ok)?;
            }
            ObjectType::ObjectAccessMethod
            | ObjectType::ObjectOpclass
            | ObjectType::ObjectOpfamily => {
                super::opclass::drop_am_object(
                    interp,
                    obj_type,
                    obj_node.as_ref(),
                    stmt.missing_ok,
                    cascade,
                )?;
            }
            ObjectType::ObjectFdw | ObjectType::ObjectForeignServer => {
                super::fdw::drop_foreign_object(
                    interp,
                    obj_type == ObjectType::ObjectFdw,
                    obj_node.as_ref(),
                    stmt.missing_ok,
                    cascade,
                )?;
            }
            ObjectType::ObjectEventTrigger => {
                super::event_triggers::drop_event_trigger(
                    interp,
                    obj_node.as_ref(),
                    stmt.missing_ok,
                )?;
            }
            ObjectType::ObjectTsconfiguration
            | ObjectType::ObjectTsdictionary
            | ObjectType::ObjectTsparser
            | ObjectType::ObjectTstemplate => {
                super::text_search::drop(
                    interp,
                    obj_type,
                    obj_node.as_ref(),
                    stmt.missing_ok,
                    cascade,
                )?;
            }
            ObjectType::ObjectConversion => {
                super::conversions::drop_conversion(interp, obj_node.as_ref(), stmt.missing_ok)?;
            }
            ObjectType::ObjectLanguage => {
                super::languages::drop_language(
                    interp,
                    obj_node.as_ref(),
                    stmt.missing_ok,
                    cascade,
                )?;
            }
            ObjectType::ObjectPublication => {
                super::publications::drop_publication(interp, obj_node.as_ref(), stmt.missing_ok)?;
            }
            ObjectType::ObjectStatisticExt => {
                super::statistics::drop_statistics(interp, obj_node.as_ref(), stmt.missing_ok)?;
            }
            ObjectType::ObjectRule => {
                super::rules::drop_rule(interp, obj_node.as_ref(), stmt.missing_ok)?;
            }
            ObjectType::ObjectTransform => {
                super::languages::drop_transform(
                    interp,
                    obj_node.as_ref(),
                    stmt.missing_ok,
                    cascade,
                )?;
            }
            _ => {}
        }
    }

    Ok(())
}

fn drop_relation(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
    cascade: bool,
    requested: ObjectType,
    named_relations: &[PgClassOid],
) -> Result<(), DdlError> {
    let names = match obj_node {
        Some(ast::Node::List(list)) => &list.items,
        _ => return Ok(()),
    };

    // The keyword `DROP` was issued with — `DROP SEQUENCE` must report
    // `sequence "x" does not exist`, not `table "x" …`, so the message
    // prefix lines up with PG's wire-protocol error.
    let requested_kind = match requested {
        ObjectType::ObjectView => "view",
        ObjectType::ObjectMatview => "materialized view",
        ObjectType::ObjectSequence => "sequence",
        ObjectType::ObjectForeignTable => "foreign table",
        _ => "table",
    };

    // makeRangeVarFromNameList: at most `catalog.schema.relation`.
    if names.len() > 3 {
        return Err(DdlError::Parse(format!(
            "improper relation name (too many dotted names): {}",
            names
                .iter()
                .filter_map(|n| super::util::node_string(n.as_ref()))
                .collect::<Vec<_>>()
                .join(".")
        )));
    }
    let (schema, name) = extract_names(names, interp);
    let Some(nsoid) = interp.namespace_oid(&schema) else {
        if missing_ok {
            return Ok(());
        }
        // RangeVarGetRelidExtended: a schema named explicitly must exist.
        if names.len() > 1 {
            return Err(DdlError::TableNotFound(super::schema_not_exist_message(
                &schema,
            )));
        }
        return Err(DdlError::TableNotFound(format!(
            "{requested_kind} \"{name}\" does not exist"
        )));
    };
    let Some(class_oid) = interp.class_by_qname.get(&(nsoid, name.clone())).copied() else {
        if missing_ok {
            return Ok(());
        }
        return Err(DdlError::TableNotFound(format!(
            "{requested_kind} \"{name}\" does not exist"
        )));
    };

    // PG renders DROP errors in terms of the relation's *actual* kind
    // (table, view, materialized view, sequence). Pick the right keyword
    // so dependency-error messages line up with PG's wire-protocol error.
    let actual_relkind = interp.pg_class.get(&class_oid).map(|c| c.relkind);
    let kind = match actual_relkind {
        Some(RelKind::View) => "view",
        Some(RelKind::MaterializedView) => "materialized view",
        Some(RelKind::Sequence) => "sequence",
        Some(RelKind::ForeignTable) => "foreign table",
        _ => "table",
    };

    // Reject a kind mismatch — `DROP SEQUENCE` on a table, `DROP TABLE` on
    // a view, etc. PG: `"x" is not a sequence`.
    let kind_matches = match requested {
        ObjectType::ObjectView => actual_relkind == Some(RelKind::View),
        ObjectType::ObjectMatview => actual_relkind == Some(RelKind::MaterializedView),
        ObjectType::ObjectSequence => actual_relkind == Some(RelKind::Sequence),
        ObjectType::ObjectForeignTable => actual_relkind == Some(RelKind::ForeignTable),
        _ => matches!(actual_relkind, Some(RelKind::Table | RelKind::Partitioned)),
    };
    if !kind_matches {
        return Err(DdlError::TableNotFound(format!(
            "\"{name}\" is not a {requested_kind}"
        )));
    }
    // RangeVarCallbackForDropRelation.
    crate::ddl::util::check_not_system_class(interp, class_oid)?;
    // findDependentObjects checks first that the relation may be dropped
    // at all: not part of another object (an identity column's sequence,
    // an extension's member).
    let desc = format!(
        "{kind} {}",
        super::depend::relation_display_name(interp, class_oid)
    );
    super::depend::check_not_owned(
        interp,
        super::depend::ObjectAddress::relation(class_oid),
        &desc,
    )?;
    drop_relation_oid(interp, class_oid, kind, cascade, named_relations, None)
}

/// Drop relation `class_oid` (a `kind`; part of what `dropped` describes,
/// when the DROP names another relation) and what depends on
/// it: its inheritance children need CASCADE (a partition goes with its
/// parent regardless), and so do views, foreign keys in other tables,
/// functions over its row type and defaults using it as a sequence —
/// unless the same DROP names them too.
fn drop_relation_oid(
    interp: &mut PgCatalog,
    class_oid: PgClassOid,
    kind: &str,
    cascade: bool,
    named_relations: &[PgClassOid],
    dropped: Option<&str>,
) -> Result<(), DdlError> {
    // The messages name it as getObjectDescription does (qualified unless
    // visible), not as written.
    let name = &super::depend::relation_display_name(interp, class_oid);
    // A partition going with its parent: the errors name what the DROP
    // names (reportDependentObjects).
    let target = dropped.map_or_else(|| format!("{kind} {name}"), str::to_owned);
    // Inheritance children depend on their parent (DEPENDENCY_NORMAL); a
    // partition is part of it (DEPENDENCY_AUTO).
    let partitioned =
        interp.pg_class.get(&class_oid).map(|c| c.relkind) == Some(RelKind::Partitioned);
    let children: Vec<PgClassOid> = super::tables::inherit::children_of(interp, class_oid);
    if !partitioned
        && !cascade
        && let Some(&child) = children.iter().find(|c| !named_relations.contains(c))
    {
        let child_name = interp
            .pg_class
            .get(&child)
            .map(|c| c.relname.clone())
            .unwrap_or_default();
        return Err(DdlError::DependencyError(format!(
            "cannot drop {target} because other objects depend on it (table \
             {child_name} depends on {kind} {name})"
        )));
    }

    // Views reading the relation, or naming its row type (a cast, a typed
    // literal).
    let mut dependent_views = views::find_dependent_views(interp, class_oid);
    if let Some(row_type) = interp.pg_class.get(&class_oid).and_then(|c| c.reltype) {
        for t in std::iter::once(row_type).chain(interp.array_type_of(row_type)) {
            for v in views::find_views_depending_on_type(interp, t) {
                if v != class_oid && !dependent_views.contains(&v) {
                    dependent_views.push(v);
                }
            }
        }
    }
    if let Some(&view) = dependent_views.first()
        && !cascade
    {
        // reportDependentObjects' DETAIL: `view v depends on table t`.
        let kind = match interp.pg_class.get(&view).map(|c| c.relkind) {
            Some(RelKind::MaterializedView) => "materialized view",
            _ => "view",
        };
        return Err(DdlError::DependencyError(format!(
            "cannot drop {target} because other objects depend on it ({kind} {} depends on \
             {target})",
            super::depend::relation_display_name(interp, view),
        )));
    }

    // PG also blocks DROP TABLE when an FK on another table targets us
    // (without CASCADE). Walk pg_constraint for FK rows whose
    // `confrelid` is this relation.
    // The partitioned tables above this partition that aren't going too.
    let mut referenced_ancestors: Vec<PgClassOid> = Vec::new();
    let mut current = class_oid;
    while let Some(parent) = interp
        .pg_inherits
        .iter()
        .find(|i| i.inhrelid == current)
        .map(|i| i.inhparent)
        .filter(|p| interp.pg_class.get(p).map(|c| c.relkind) == Some(RelKind::Partitioned))
    {
        if !named_relations.contains(&parent) {
            referenced_ancestors.push(parent);
        }
        current = parent;
    }
    // Its partitions go with it (their DEPENDENCY_AUTO on it), and their
    // foreign keys with them — as do the whole trees of what the DROP
    // names (a partition dropped with its parent: its siblings too).
    let going: Vec<PgClassOid> = named_relations
        .iter()
        .copied()
        .chain(std::iter::once(class_oid))
        .flat_map(|r| crate::ddl::tables::inherit::all_inheritors(interp, r))
        .collect();
    let dependent_fks: Vec<(crate::pg_catalog::PgConstraint, String)> = interp
        .pg_constraint
        .values()
        .filter(|c| {
            matches!(c.contype, crate::pg_catalog::ConType::ForeignKey)
                && (c.confrelid == Some(class_oid)
                    || c.confrelid.is_some_and(|r| referenced_ancestors.contains(&r)))
                // Its own foreign keys, and its partitions', go with it.
                && !going.contains(&c.conrelid)
                && !named_relations.contains(&c.conrelid)
                // A clone goes with its parent.
                && crate::ddl::tables::foreign_keys::fk_parent(interp, c.oid).is_none()
        })
        .filter_map(|c| {
            let owner = interp.pg_class.get(&c.conrelid)?;
            let nsname = interp.namespace_name(owner.relnamespace)?;
            Some((
                c.clone(),
                QualifiedName::new(nsname, &owner.relname).to_string(),
            ))
        })
        .collect();
    if let Some((fk, _)) = dependent_fks.first()
        && !cascade
    {
        // `constraint c_x_fkey on table c depends on table t`.
        return Err(DdlError::DependencyError(format!(
            "cannot drop {target} because other objects depend on it (constraint {} on table {} \
             depends on {target})",
            fk.conname,
            super::depend::relation_display_name(interp, fk.conrelid),
        )));
    }

    // Functions taking or returning the relation's row type.
    let row_types: Vec<crate::oid::PgTypeOid> = interp
        .pg_class
        .get(&class_oid)
        .and_then(|c| c.reltype)
        .into_iter()
        .flat_map(|t| std::iter::once(t).chain(interp.array_type_of(t)))
        .collect();
    let dependent_functions = functions_using_types(interp, &row_types);
    if !dependent_functions.is_empty() && !cascade {
        return Err(DdlError::DependencyError(format!(
            "cannot drop {target} because other objects depend on it \
             (function {} depends on type {name})",
            describe_function(interp, dependent_functions[0]),
        )));
    }
    // Columns of other relations holding the row type (or its array), and
    // domains / range types over it: each depends on the type, which is
    // internal to the relation.
    let mut dependent_columns: Vec<(PgClassOid, String)> = interp
        .pg_attribute
        .iter()
        .filter(|(relid, _)| **relid != class_oid && !named_relations.contains(relid))
        .filter(|(relid, _)| {
            interp
                .pg_class
                .get(relid)
                .is_some_and(|c| c.relkind != RelKind::View)
        })
        .flat_map(|(&relid, attrs)| {
            attrs
                .iter()
                .filter(|a| row_types.contains(&a.atttypid))
                .map(move |a| (relid, a.attname.clone()))
        })
        .collect();
    dependent_columns.sort();
    let mut dependent_types: Vec<crate::oid::PgTypeOid> = interp
        .pg_type
        .values()
        .filter(|t| t.typbasetype.is_some_and(|b| row_types.contains(&b)))
        .map(|t| t.oid)
        .chain(
            interp
                .pg_range
                .values()
                .filter(|r| row_types.contains(&r.rngsubtype))
                .map(|r| r.rngtypid),
        )
        .collect();
    dependent_types.sort();
    if !cascade {
        if let Some((relid, column)) = dependent_columns.first() {
            let owner = interp.pg_class.get(relid);
            let owner_kind = match owner.map(|c| c.relkind) {
                Some(RelKind::CompositeType) => "composite type",
                Some(RelKind::MaterializedView) => "materialized view",
                Some(RelKind::ForeignTable) => "foreign table",
                _ => "table",
            };
            return Err(DdlError::DependencyError(format!(
                "cannot drop {target} because other objects depend on it (column {column} \
                 of {owner_kind} {} depends on type {name})",
                owner.map(|c| c.relname.as_str()).unwrap_or("?"),
            )));
        }
        if let Some(t) = dependent_types.first() {
            return Err(DdlError::DependencyError(format!(
                "cannot drop {target} because other objects depend on it (type {} depends \
                 on type {name})",
                format_type_for_message(interp, *t),
            )));
        }
    }
    // Column defaults using the sequence (`nextval('s')`).
    let dependent_defaults = defaults_using_sequence(interp, class_oid);
    if let Some(&(relid, attnum)) = dependent_defaults.first()
        && !cascade
    {
        let table = interp
            .pg_class
            .get(&relid)
            .map(|c| c.relname.clone())
            .unwrap_or_default();
        let column = interp
            .attributes_of(relid)
            .iter()
            .find(|a| a.attnum == attnum)
            .map(|a| a.attname.clone())
            .unwrap_or_default();
        return Err(DdlError::DependencyError(format!(
            "cannot drop {target} because other objects depend on it \
             (default value for column {column} of table {table} depends on {kind} {name})"
        )));
    }

    // What else depends on it (SQL function bodies, rules, policies, ...),
    // and whether it is part of another object (an identity column's
    // sequence, an extension's table).
    let addr = super::depend::ObjectAddress::relation(class_oid);
    let desc = format!("{kind} {name}");
    super::depend::check_not_owned(interp, addr, &desc)?;
    super::depend::drop_member_dependents(interp, addr, &target, cascade)?;
    if !dependent_views.is_empty() {
        views::drop_views(interp, &dependent_views);
    }
    drop_functions_cascade(interp, &dependent_functions);
    // CASCADE drops those columns (not their relations) and types.
    for (relid, column) in dependent_columns {
        if let Some(attnum) = interp.attribute_by_name(relid, &column).map(|a| a.attnum) {
            super::sequences::drop_sequences_owned_by_column(interp, relid, attnum);
        }
        if let Some(attrs) = interp.pg_attribute.get_mut(&relid) {
            attrs.retain(|a| a.attname != column);
        }
    }
    for t in dependent_types {
        let Some(typ) = interp.pg_type.get(&t) else {
            continue;
        };
        let schema = interp
            .namespace_name(typ.typnamespace)
            .unwrap_or_default()
            .to_owned();
        let type_name = Some(typedpg_pg_query::ast::Node::TypeName(
            typedpg_pg_query::ast::TypeName {
                names: [schema, typ.typname.clone()]
                    .into_iter()
                    .map(|s| {
                        Some(typedpg_pg_query::ast::Node::String(
                            typedpg_pg_query::ast::String { sval: s }.into(),
                        ))
                    })
                    .collect(),
                ..Default::default()
            }
            .into(),
        ));
        drop_type(interp, type_name.as_ref(), true, true)?;
    }
    for (relid, attnum) in dependent_defaults {
        // DROP ... CASCADE drops the default expression, not the column.
        if let Some(attrs) = interp.pg_attribute.get_mut(&relid)
            && let Some(a) = attrs.iter_mut().find(|a| a.attnum == attnum)
        {
            a.atthasdef = false;
        }
        interp.attr_default_types.remove(&(relid, attnum));
        interp.attr_default_exprs.remove(&(relid, attnum));
        super::defaults::forget_default_dependencies(interp, relid, attnum);
    }
    if cascade && !dependent_fks.is_empty() {
        let fk_oids: Vec<_> = dependent_fks.iter().map(|(c, _)| c.oid).collect();
        for oid in fk_oids {
            interp.pg_constraint.remove(&oid);
            crate::ddl::tables::foreign_keys::drop_fk_clones(interp, oid);
        }
    }

    let mut going: Vec<PgClassOid> = named_relations.to_vec();
    going.push(class_oid);
    for child in children {
        if named_relations.contains(&child) || !interp.pg_class.contains_key(&child) {
            continue;
        }
        drop_relation_oid(interp, child, "table", cascade, &going, Some(&target))?;
    }

    drop_relation_by_oid(interp, class_oid);
    Ok(())
}

/// Functions whose arguments or result use one of `types` — PG records a
/// normal dependency from the function on each such type.
fn functions_using_types(
    interp: &PgCatalog,
    types: &[crate::oid::PgTypeOid],
) -> Vec<crate::oid::PgProcOid> {
    if types.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<crate::oid::PgProcOid> = interp
        .pg_proc
        .values()
        .filter(|p| {
            types.contains(&p.prorettype)
                || p.proargtypes.iter().any(|t| types.contains(t))
                || p.proallargtypes.iter().any(|t| types.contains(t))
        })
        .map(|p| p.oid)
        .collect();
    out.sort();
    out
}

/// `name(argtypes)` as PG's `getObjectDescription` shows a function.
fn describe_function(interp: &PgCatalog, oid: crate::oid::PgProcOid) -> String {
    let Some(p) = interp.pg_proc.get(&oid) else {
        return String::new();
    };
    let args = p
        .proargtypes
        .iter()
        .map(|&t| format_type_for_message(interp, t))
        .collect::<Vec<_>>()
        .join(",");
    format!("{}({args})", p.proname)
}

/// DROP ... CASCADE of functions: views calling them go too.
pub(crate) fn drop_functions_cascade(interp: &mut PgCatalog, procs: &[crate::oid::PgProcOid]) {
    for &proc_oid in procs {
        // With what depends on it (an operator it implements) — or, for an
        // extension's member, the whole extension.
        let addr = super::depend::ObjectAddress::proc(proc_oid);
        if super::depend::object_exists(interp, addr) {
            let _ = super::depend::cascade_delete(interp, addr);
        }
        let views_on = views::find_views_depending_on_function(interp, proc_oid);
        if !views_on.is_empty() {
            views::drop_views(interp, &views_on);
        }
        interp.remove_pg_proc(proc_oid);
        let obj = crate::oid::PgGenericOid::from_nonzero(proc_oid.into_nonzero());
        interp.remove_dependencies_of(PG_PROC_RELID, obj);
        interp.remove_dependencies_on(PG_PROC_RELID, obj);
    }
}

/// `(relid, attnum)` of the column defaults that reference sequence `seq`.
fn defaults_using_sequence(interp: &PgCatalog, seq: PgClassOid) -> Vec<(PgClassOid, i16)> {
    let seq_obj = crate::oid::PgGenericOid::from_nonzero(seq.into_nonzero());
    interp
        .iter_pg_depend()
        .filter(|d| {
            d.classid == PG_CLASS_RELID
                && d.refclassid == PG_CLASS_RELID
                && d.refobjid == seq_obj
                && d.objsubid > 0
                && matches!(d.deptype, crate::pg_catalog::DepType::Normal)
        })
        .filter_map(|d| Some((PgClassOid::new(d.objid.get())?, d.objsubid)))
        .collect()
}

/// Remove a relation row + its `pg_attribute` rows + the composite type +
/// the array wrapping the composite. Mirrors what `DROP TABLE` /
/// `DROP VIEW` does in PG.
pub(crate) fn drop_relation_by_oid(interp: &mut PgCatalog, class_oid: PgClassOid) {
    // What depends on its row type (or the array over it) goes too: the
    // type is part of the relation.
    if let Some(row_type) = interp.pg_class.get(&class_oid).and_then(|c| c.reltype) {
        let addr = super::depend::ObjectAddress::type_(row_type);
        let desc = super::depend::describe(interp, addr);
        let _ = super::depend::drop_dependents(interp, addr, &desc, true);
    }
    // Sequences the relation owns (serial / identity / OWNED BY) go with it.
    let owned = super::sequences::owned_sequences(interp, class_oid, None);
    let Some(class) = interp.remove_pg_class(class_oid) else {
        return;
    };
    for seq in owned {
        drop_relation_by_oid(interp, seq);
    }
    let class_obj = crate::oid::PgGenericOid::from_nonzero(class_oid.into_nonzero());
    interp.remove_dependencies_of(PG_CLASS_RELID, class_obj);
    interp.remove_dependencies_on(PG_CLASS_RELID, class_obj);
    interp.remove_pg_constraints_of(class_oid);
    interp.remove_pg_rewrites_of(class_oid);
    interp
        .pg_inherits
        .retain(|i| i.inhrelid != class_oid && i.inhparent != class_oid);

    // Tear down indexes whose `indrelid` is this relation, and the matching
    // pg_class rows for each index. PG cascades indexes with the table they
    // sit on; the analyzer mirrors that without an extra DROP CASCADE.
    if matches!(
        class.relkind,
        RelKind::Table | RelKind::Partitioned | RelKind::MaterializedView
    ) {
        let index_oids = interp.remove_pg_indexes_of(class_oid);
        for idx_oid in index_oids {
            interp.remove_pg_class(idx_oid);
            let idx_obj = crate::oid::PgGenericOid::from_nonzero(idx_oid.into_nonzero());
            interp.remove_dependencies_of(PG_CLASS_RELID, idx_obj);
            interp.remove_dependencies_on(PG_CLASS_RELID, idx_obj);
        }
    }

    if let Some(reltype) = class.reltype {
        // Find and drop the array type whose typelem points at the composite;
        // what the types depended on goes with them (an extension's
        // membership: an extension script dropping a view).
        let array = interp.array_type_of(reltype);
        for t in array.into_iter().chain(std::iter::once(reltype)) {
            interp.remove_pg_type(t);
            let obj = crate::oid::PgGenericOid::from_nonzero(t.into_nonzero());
            interp.remove_dependencies_of(PG_TYPE_RELID, obj);
        }
    }
}

/// `DROP INDEX [IF EXISTS] name [, …]`. Resolves the index by `pg_class.oid`
/// (relkind = 'i'), tears down both the `pg_class` row and the matching
/// `pg_index` row. Also removes the `pg_constraint` row that
/// `CREATE UNIQUE INDEX` may have synthesized for ON CONFLICT matching.
fn drop_index(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
    cascade: bool,
) -> Result<(), DdlError> {
    let names = match obj_node {
        Some(ast::Node::List(list)) => &list.items,
        _ => return Ok(()),
    };
    let (schema, name) = extract_names(names, interp);
    let Some(nsoid) = interp.namespace_oid(&schema) else {
        if missing_ok {
            return Ok(());
        }
        // RangeVarGetRelidExtended: a schema named explicitly must exist.
        if names.len() > 1 {
            return Err(DdlError::TableNotFound(super::schema_not_exist_message(
                &schema,
            )));
        }
        return Err(DdlError::DependencyError(format!(
            "index \"{name}\" does not exist"
        )));
    };
    let Some(class_oid) = interp.class_by_qname.get(&(nsoid, name.clone())).copied() else {
        if missing_ok {
            return Ok(());
        }
        return Err(DdlError::DependencyError(format!(
            "index \"{name}\" does not exist"
        )));
    };

    // Reject if the resolved relation isn't an index — PG: `"X" is not an index`.
    if !matches!(
        interp.pg_class.get(&class_oid).map(|c| c.relkind),
        Some(RelKind::Index | RelKind::PartitionedIndex)
    ) {
        return Err(DdlError::DependencyError(format!(
            "\"{name}\" is not an index"
        )));
    }
    // The messages name it as getObjectDescription does (quoted when it
    // needs it, qualified unless visible).
    let shown = super::depend::relation_display_name(interp, class_oid);
    // RangeVarCallbackForDropRelation: a system catalog's index stays.
    crate::ddl::util::check_not_system_class(interp, class_oid)?;
    // findDependentObjects: a pinned one (allow_system_table_mods let it
    // through) is required by the database system, before any constraint
    // that owns it.
    if super::depend::is_pinned(super::depend::ObjectAddress::relation(class_oid)) {
        return Err(DdlError::DependencyError(format!(
            "cannot drop index {} because it is required by the database system",
            super::depend::relation_display_name(interp, class_oid)
        )));
    }

    // A partition's copy of a partitioned index goes only with its parent
    // (findDependentObjects); the parent takes its copies along.
    if let Some(parent) = crate::ddl::tables::partidx::parent_index_of(interp, class_oid) {
        let parent_name = super::depend::relation_display_name(interp, parent);
        return Err(DdlError::DependencyError(format!(
            "cannot drop index {shown} because index {parent_name} requires it (You can drop \
             index {parent_name} instead.)"
        )));
    }
    // An index backing a constraint goes only with the constraint.
    if let Some(table) = interp.pg_index.get(&class_oid).map(|i| i.indrelid)
        && interp.pg_constraint.values().any(|c| {
            c.conrelid == table
                && c.conname == name
                && matches!(
                    c.contype,
                    crate::pg_catalog::ConType::PrimaryKey
                        | crate::pg_catalog::ConType::Unique
                        | crate::pg_catalog::ConType::Exclusion
                )
        })
    {
        let table_name = super::depend::relation_display_name(interp, table);
        return Err(DdlError::DependencyError(format!(
            "cannot drop index {shown} because constraint {name} on table {table_name} requires \
             it (You can drop constraint {name} on table {table_name} instead.)"
        )));
    }
    // A foreign key referencing the index's columns depends on it.
    if let Some(index) = interp.pg_index.get(&class_oid).cloned()
        && index.indisunique
        && index.indpred.is_none()
        && index.indexprs.is_empty()
    {
        let key: std::collections::BTreeSet<i16> = index.indkey
            [..(index.indnkeyatts.max(0) as usize).min(index.indkey.len())]
            .iter()
            .copied()
            .collect();
        let fks = crate::ddl::tables::foreign_keys::fks_relying_on(
            interp,
            index.indrelid,
            &key,
            class_oid,
        );
        if let Some(&first) = fks.first() {
            if !cascade {
                let fk = interp.pg_constraint.get(&first).cloned();
                let detail = fk.map(|c| {
                    format!(
                        " (constraint {} on table {} depends on index {shown})",
                        c.conname,
                        super::depend::relation_display_name(interp, c.conrelid)
                    )
                });
                return Err(DdlError::DependencyError(format!(
                    "cannot drop index {shown} because other objects depend on it{}",
                    detail.unwrap_or_default()
                )));
            }
            for fk in fks {
                crate::ddl::tables::foreign_keys::drop_fk_cascaded(interp, fk);
            }
        }
    }
    // A foreign key relying on a partition's copy of the index depends on
    // it too.
    let copy_fks = crate::ddl::tables::partidx::fks_relying_on_copies(interp, class_oid);
    if let Some(&(fk, copy)) = copy_fks.first() {
        if !cascade {
            let rel = |oid| super::depend::relation_display_name(interp, oid);
            let (conname, table) = interp
                .pg_constraint
                .get(&fk)
                .map(|c| (c.conname.clone(), rel(c.conrelid)))
                .unwrap_or_default();
            return Err(DdlError::DependencyError(format!(
                "cannot drop index {shown} because other objects depend on it (constraint \
                 {conname} on table {table} depends on index {})",
                rel(copy)
            )));
        }
        for (fk, _) in copy_fks {
            crate::ddl::tables::foreign_keys::drop_fk_cascaded(interp, fk);
        }
    }
    // A partition's constraint whose index this one adopted depends on it
    // (through the index): CASCADE drops it, and what references it.
    let children = crate::ddl::tables::partidx::child_indexes(interp, class_oid);
    let child_constraints: Vec<_> = children
        .iter()
        .filter_map(|&child| {
            crate::ddl::tables::partidx::backing_constraint(interp, child).map(|c| (child, c))
        })
        .collect();
    if let Some((_, con)) = child_constraints.iter().find(|(_, c)| c.conislocal)
        && !cascade
    {
        let table_name = super::depend::relation_display_name(interp, con.conrelid);
        return Err(DdlError::DependencyError(format!(
            "cannot drop index {shown} because other objects depend on it (constraint {} on \
             table {table_name} depends on index {shown})",
            con.conname
        )));
    }
    for (child, con) in child_constraints {
        let key: std::collections::BTreeSet<i16> = con.conkey.iter().copied().collect();
        for fk in
            crate::ddl::tables::foreign_keys::fks_relying_on(interp, con.conrelid, &key, child)
        {
            crate::ddl::tables::foreign_keys::drop_fk_cascaded(interp, fk);
        }
        interp.pg_constraint.remove(&con.oid);
    }
    for child in children {
        interp.remove_pg_index(child);
        interp.remove_pg_class(child);
    }
    interp.remove_pg_index(class_oid);
    // Drop the synthesized UNIQUE pg_constraint row that ON CONFLICT
    // matching consults — its `conname` mirrors the index name and
    // `conrelid` points at the indexed table.
    let synth_oids: Vec<_> = interp
        .pg_constraint
        .values()
        .filter(|c| matches!(c.contype, crate::pg_catalog::ConType::Unique) && c.conname == name)
        .map(|c| c.oid)
        .collect();
    for oid in synth_oids {
        interp.pg_constraint.remove(&oid);
    }
    interp.remove_pg_class(class_oid);
    let obj = crate::oid::PgGenericOid::from_nonzero(class_oid.into_nonzero());
    interp.remove_dependencies_of(PG_CLASS_RELID, obj);
    interp.remove_dependencies_on(PG_CLASS_RELID, obj);
    Ok(())
}

fn drop_type(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
    cascade: bool,
) -> Result<(), DdlError> {
    let names: &[Option<typedpg_pg_query::ast::Node>] = match obj_node {
        Some(ast::Node::TypeName(tn)) => &tn.names,
        Some(ast::Node::List(list)) => &list.items,
        _ => return Ok(()),
    };

    let type_oid = match obj_node {
        // LookupTypeNameOid: `e[]` names e's array type.
        Some(ast::Node::TypeName(tn)) => match super::util::lookup_type_name(tn, interp) {
            Ok(oid) => oid,
            Err(_) if missing_ok => return Ok(()),
            Err(e) => return Err(e),
        },
        _ => {
            let (schema, name) = extract_names(names, interp);
            // typenameType's wording: the name as written.
            let written = names
                .iter()
                .filter_map(|n| node_string(n.as_ref()))
                .collect::<Vec<_>>()
                .join(".");
            let Some(nsoid) = interp.namespace_oid(&schema) else {
                if missing_ok {
                    return Ok(());
                }
                return Err(DdlError::TypeNotFound(super::schema_not_exist_message(
                    &schema,
                )));
            };
            let Some(type_oid) = interp.type_by_qname.get(&(nsoid, name.clone())).copied() else {
                if missing_ok {
                    return Ok(());
                }
                return Err(DdlError::TypeNotFound(format!(
                    "type \"{written}\" does not exist"
                )));
            };
            type_oid
        }
    };
    // The messages name it as format_type_be does (qualified unless
    // visible), not as written.
    let name = format_type_for_message(interp, type_oid);
    // findDependentObjects checks first that the type may be dropped at
    // all: not a built-in one, nor part of another object (a range type's
    // multirange, an array type's element, a table's row type).
    let addr = super::depend::ObjectAddress::type_(type_oid);
    let desc = format!("type {name}");
    super::depend::check_not_owned(interp, addr, &desc)?;
    let deps = TypeDependents::of(interp, type_oid);

    // Typed tables (`reloftype`) depend on their type.
    if let Some(&table) = deps.typed_tables.first()
        && !cascade
    {
        return Err(DdlError::DependencyError(format!(
            "cannot drop type {name} because other objects depend on it (table {} depends \
             on type {name})",
            interp
                .pg_class
                .get(&table)
                .map(|c| c.relname.as_str())
                .unwrap_or("?")
        )));
    }

    if !deps.relations.is_empty() && !cascade {
        let detail = column_dependent_detail(interp, &deps.relations, &deps.own_types)
            .unwrap_or_else(|| {
                let dep_names: Vec<String> = deps
                    .relations
                    .iter()
                    .filter_map(|&v| {
                        let c = interp.pg_class.get(&v)?;
                        let nsname = interp.namespace_name(c.relnamespace).unwrap_or("?");
                        Some(QualifiedName::new(nsname, &c.relname).to_string())
                    })
                    .collect();
                format!("table(s) {} depend on this type", dep_names.join(", "))
            });
        return Err(DdlError::DependencyError(format!(
            "cannot drop type {name} because other objects depend on it ({detail})"
        )));
    }

    // Views can also reach a type through `AstBinding::Type` (CAST targets,
    // typed literals). Those entries live in pg_depend with refclassid =
    // PG_TYPE_RELID, so a separate lookup catches them — block without
    // CASCADE and drop them transitively otherwise.
    if let Some(&view) = deps.views.first()
        && !cascade
    {
        return Err(DdlError::DependencyError(format!(
            "cannot drop type {name} because other objects depend on it ({})",
            view_dependent_detail(interp, view, &format!("type {name}")),
        )));
    }

    if !deps.functions.is_empty() && !cascade {
        return Err(DdlError::DependencyError(format!(
            "cannot drop type {name} because other objects depend on it \
             (function {} depends on type {name})",
            describe_function(interp, deps.functions[0]),
        )));
    }
    // What else pg_depend knows depends on it (a cast, a base type's
    // functions, ...).
    super::depend::drop_dependents(interp, addr, &desc, cascade)?;
    // The array type is internal to it (DEPENDENCY_INTERNAL): what depends
    // on the array (a `NULL::_t` cast, a `'t[]'::regtype` literal) depends
    // on the type.
    if let Some(array) = deps.array {
        let array_addr = super::depend::ObjectAddress::type_(array);
        super::depend::drop_dependents(interp, array_addr, &desc, cascade)?;
    }
    drop_type_oid(interp, type_oid, deps);
    Ok(())
}

/// What depends on a type the way `drop_type` handles directly.
/// reportDependentObjects' DETAIL line for the first of `relations` with a
/// column of one of `types` (getObjectDescription: `column c of table t
/// depends on type e[]`); the last such column, as PG lists it first.
fn column_dependent_detail(
    interp: &PgCatalog,
    relations: &[PgClassOid],
    types: &[PgTypeOid],
) -> Option<String> {
    relations.iter().find_map(|&relid| {
        let attr = interp
            .attributes_of(relid)
            .iter()
            .filter(|a| a.attnum > 0 && types.contains(&a.atttypid))
            .max_by_key(|a| a.attnum)?;
        let relation = super::depend::relation_display_name(interp, relid);
        let type_name = format_type_for_message(interp, attr.atttypid);
        let kind = match interp.pg_class.get(&relid).map(|c| c.relkind) {
            Some(RelKind::CompositeType) => "composite type",
            // A view's rule depends on the type, not its column.
            Some(RelKind::View) => {
                return Some(format!("view {relation} depends on type {type_name}"));
            }
            Some(RelKind::MaterializedView) => {
                return Some(format!(
                    "materialized view {relation} depends on type {type_name}"
                ));
            }
            Some(RelKind::ForeignTable) => "foreign table",
            _ => "table",
        };
        Some(format!(
            "column {} of {kind} {} depends on type {}",
            attr.attname,
            super::depend::relation_display_name(interp, relid),
            format_type_for_message(interp, attr.atttypid)
        ))
    })
}

struct TypeDependents {
    /// The type, its array type, and a range type's multirange type and
    /// its array.
    own_types: Vec<PgTypeOid>,
    array: Option<PgTypeOid>,
    /// A range type's constructor functions (DEPENDENCY_INTERNAL: they go
    /// along).
    constructors: Vec<crate::oid::PgProcOid>,
    /// Relations with a column of one of `own_types`.
    relations: Vec<PgClassOid>,
    typed_tables: Vec<PgClassOid>,
    views: Vec<PgClassOid>,
    functions: Vec<crate::oid::PgProcOid>,
}

impl TypeDependents {
    fn of(interp: &PgCatalog, type_oid: PgTypeOid) -> Self {
        let array = interp.array_type_of(type_oid);
        // A range type's multirange type and the constructor functions of
        // both are internal to it (DEPENDENCY_INTERNAL): they go along, and
        // only what depends on them in turn needs CASCADE.
        let multirange = interp.pg_range.get(&type_oid).and_then(|r| r.rngmultitypid);
        let own_types: Vec<PgTypeOid> = [Some(type_oid), array]
            .into_iter()
            .chain(
                multirange
                    .into_iter()
                    .flat_map(|mr| [Some(mr), interp.array_type_of(mr)]),
            )
            .flatten()
            .collect();
        // makeRangeConstructors / makeMultirangeConstructors record each
        // constructor as part of the type it builds.
        let mut constructors: Vec<crate::oid::PgProcOid> = interp
            .pg_depend
            .iter()
            .filter(|d| {
                d.classid == PG_PROC_RELID
                    && d.refclassid == PG_TYPE_RELID
                    && d.deptype == crate::pg_catalog::DepType::Internal
                    && own_types.iter().any(|t| t.get() == d.refobjid.get())
            })
            .filter_map(|d| PgProcOid::new(d.objid.get()))
            .collect();
        constructors.sort();
        constructors.dedup();
        let relations: Vec<PgClassOid> = interp
            .pg_attribute
            .iter()
            .filter_map(|(&relid, attrs)| {
                attrs
                    .iter()
                    .any(|a| own_types.contains(&a.atttypid))
                    .then_some(relid)
            })
            .collect();
        let functions = functions_using_types(interp, &own_types)
            .into_iter()
            .filter(|f| !constructors.contains(f))
            .collect();
        Self {
            typed_tables: crate::ddl::tables::typed::typed_tables_of(interp, type_oid),
            // Views on the array type too (it is internal to the type).
            views: {
                let mut views: Vec<PgClassOid> = [Some(type_oid), array]
                    .into_iter()
                    .flatten()
                    .flat_map(|t| views::find_views_depending_on_type(interp, t))
                    .collect();
                views.sort();
                views.dedup();
                views
            },
            own_types,
            array,
            constructors,
            relations,
            functions,
        }
    }
}

/// DROP TYPE ... CASCADE of `type_oid` once it was decided to go (a
/// dependent type in a cascade, a type of a dropped schema or extension):
/// typed tables, the columns of the type, views and functions using it go
/// with it.
pub(crate) fn drop_type_cascade(interp: &mut PgCatalog, type_oid: PgTypeOid) {
    if !interp.pg_type.contains_key(&type_oid) {
        return;
    }
    let addr = super::depend::ObjectAddress::type_(type_oid);
    let desc = super::depend::describe(interp, addr);
    let _ = super::depend::drop_dependents(interp, addr, &desc, true);
    if let Some(array) = interp.array_type_of(type_oid) {
        let array_addr = super::depend::ObjectAddress::type_(array);
        let _ = super::depend::drop_dependents(interp, array_addr, &desc, true);
    }
    let deps = TypeDependents::of(interp, type_oid);
    drop_type_oid(interp, type_oid, deps);
}

/// What goes with column `attnum` of `relid` when a cascade drops it
/// (findDependentObjects): the constraints and indexes over it — its
/// not-null and CHECK constraints, a key or index containing it — and its
/// default, statistics, privileges and options.
fn drop_column_objects(interp: &mut PgCatalog, relid: PgClassOid, attnum: i16) {
    let indexes: Vec<PgClassOid> = interp
        .pg_index
        .values()
        .filter(|i| i.indrelid == relid && i.indkey.contains(&attnum))
        .map(|i| i.indexrelid)
        .collect();
    let index_names: Vec<String> = indexes
        .iter()
        .filter_map(|i| interp.pg_class.get(i).map(|c| c.relname.clone()))
        .collect();
    interp.pg_constraint.retain(|_, c| {
        !(c.conrelid == relid && (c.conkey.contains(&attnum) || index_names.contains(&c.conname)))
    });
    for index in indexes {
        interp.remove_pg_index(index);
        interp.remove_pg_class(index);
        let obj = crate::oid::PgGenericOid::from_nonzero(index.into_nonzero());
        interp.remove_dependencies_of(PG_CLASS_RELID, obj);
        interp.remove_dependencies_on(PG_CLASS_RELID, obj);
    }
    interp.attr_default_types.remove(&(relid, attnum));
    interp.attr_default_exprs.remove(&(relid, attnum));
    interp.attr_storage.remove(&(relid, attnum));
    interp.attr_compression.remove(&(relid, attnum));
    interp.generated_refs.remove(&(relid, attnum));
    interp.acls.forget_column(relid, attnum);
    interp.foreign_data.forget_column(relid, attnum);
    super::statistics::drop_column_statistics(interp, relid, attnum);
    super::defaults::forget_default_dependencies(interp, relid, attnum);
    super::sequences::drop_sequences_owned_by_column(interp, relid, attnum);
}

/// Remove `type_oid` and what `deps` found depending on it.
fn drop_type_oid(interp: &mut PgCatalog, type_oid: PgTypeOid, deps: TypeDependents) {
    for &table in &deps.typed_tables {
        drop_relation_by_oid(interp, table);
    }
    // A view with a column of the type goes whole (its rule depends on
    // the type), and so does a view reading a table column that goes.
    let mut dropped_views: Vec<PgClassOid> = deps.views.clone();
    for relid in &deps.relations {
        let is_view = matches!(
            interp.pg_class.get(relid).map(|c| c.relkind),
            Some(RelKind::View | RelKind::MaterializedView)
        );
        if is_view {
            dropped_views.push(*relid);
            continue;
        }
        let columns: Vec<String> = interp
            .attributes_of(*relid)
            .iter()
            .filter(|a| deps.own_types.contains(&a.atttypid))
            .map(|a| a.attname.clone())
            .collect();
        for column in columns {
            dropped_views.extend(views::find_views_depending_on_column(
                interp, *relid, &column,
            ));
        }
    }
    dropped_views.sort();
    dropped_views.dedup();
    dropped_views.retain(|v| interp.pg_class.contains_key(v));
    if !dropped_views.is_empty() {
        views::drop_views(interp, &dropped_views);
    }
    for relid in &deps.relations {
        if !interp.pg_class.contains_key(relid) {
            continue;
        }
        let dropped: Vec<i16> = interp
            .attributes_of(*relid)
            .iter()
            .filter(|a| deps.own_types.contains(&a.atttypid))
            .map(|a| a.attnum)
            .collect();
        for attnum in dropped {
            drop_column_objects(interp, *relid, attnum);
        }
        if let Some(attrs) = interp.pg_attribute.get_mut(relid) {
            attrs.retain(|a| !deps.own_types.contains(&a.atttypid));
        }
    }
    drop_functions_cascade(interp, &deps.functions);
    for proc in deps.constructors {
        interp.remove_pg_proc(proc);
    }
    for mr_type in deps
        .own_types
        .iter()
        .copied()
        .filter(|t| *t != type_oid && Some(*t) != deps.array)
    {
        interp.remove_pg_type(mr_type);
    }
    if let Some(arr_oid) = deps.array {
        interp.remove_pg_type(arr_oid);
        let arr_obj = crate::oid::PgGenericOid::from_nonzero(arr_oid.into_nonzero());
        interp.remove_dependencies_of(PG_TYPE_RELID, arr_obj);
        interp.remove_dependencies_on(PG_TYPE_RELID, arr_obj);
    }
    // A composite type's relation (relkind 'c') is internal to it: it goes
    // along, and with it its attributes and what they depend on.
    if let Some(rel) = interp
        .pg_type
        .get(&type_oid)
        .and_then(|t| t.typrelid)
        .filter(|r| interp.pg_class.get(r).map(|c| c.relkind) == Some(RelKind::CompositeType))
    {
        drop_relation_by_oid(interp, rel);
    }
    interp.remove_pg_type(type_oid);
    let type_obj = crate::oid::PgGenericOid::from_nonzero(type_oid.into_nonzero());
    interp.remove_dependencies_of(PG_TYPE_RELID, type_obj);
    interp.remove_dependencies_on(PG_TYPE_RELID, type_obj);
}

fn drop_extension(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
    cascade: bool,
) -> Result<(), DdlError> {
    let name = match obj_node {
        Some(ast::Node::String(s)) => s.sval.clone(),
        _ => return Ok(()),
    };

    let Some(ext_oid) = interp.extension_by_name.get(&name).copied() else {
        if missing_ok {
            return Ok(());
        }
        return Err(DdlError::ExtensionError(format!(
            "extension \"{name}\" does not exist"
        )));
    };
    drop_extension_oid(interp, ext_oid, cascade)
}

/// Drop extension `ext_oid` with its members — named by a DROP EXTENSION,
/// or reached by a cascade through one of its members.
pub(crate) fn drop_extension_oid(
    interp: &mut PgCatalog,
    ext_oid: crate::oid::PgExtensionOid,
    cascade: bool,
) -> Result<(), DdlError> {
    let Some(name) = interp.pg_extension.get(&ext_oid).map(|e| e.extname.clone()) else {
        return Ok(());
    };

    // Collect every (classid, objid) the extension created via pg_depend.
    let owned: Vec<(PgClassOid, crate::oid::PgGenericOid)> =
        interp.extension_objects(ext_oid).collect();
    let members: Vec<super::depend::ObjectAddress> = owned
        .iter()
        .map(|&(classid, objid)| super::depend::ObjectAddress {
            classid,
            objid,
            objsubid: 0,
        })
        .collect();

    // The other extensions the same DROP names go together with this one
    // (performMultipleDeletions): their members are no outside dependents.
    let outer_targets = super::depend::drop_targets();
    let together: Vec<(PgClassOid, crate::oid::PgGenericOid)> = outer_targets
        .iter()
        .filter(|t| t.classid == PG_EXTENSION_RELID && t.objid.get() != ext_oid.get())
        .filter_map(|t| crate::oid::PgExtensionOid::new(t.objid.get()))
        .flat_map(|other| interp.extension_objects(other).collect::<Vec<_>>())
        .chain(owned.iter().copied())
        .collect();
    let together_targets: Vec<super::depend::ObjectAddress> = outer_targets
        .into_iter()
        .chain(
            together
                .iter()
                .map(|&(classid, objid)| super::depend::ObjectAddress {
                    classid,
                    objid,
                    objsubid: 0,
                }),
        )
        .collect();

    // What depends on a member from outside the extension (a column of its
    // type, an index using its operator class, ...) needs CASCADE, and goes
    // with it.
    let desc = format!("extension {name}");
    let is_member = |classid: PgClassOid, oid: u32| {
        together
            .iter()
            .any(|(c, o)| *c == classid && o.get() == oid)
    };
    if !cascade {
        // An extension that requires this one depends on it
        // (CreateExtensionInternal records it).
        let mut dependents: Vec<(crate::oid::PgExtensionOid, String)> = interp
            .pg_extension
            .values()
            .filter(|e| {
                super::extensions::requires(&e.extname).contains(&name.as_str())
                    && !together_targets
                        .iter()
                        .any(|t| t.classid == PG_EXTENSION_RELID && t.objid.get() == e.oid.get())
            })
            .map(|e| (e.oid, e.extname.clone()))
            .collect();
        dependents.sort();
        if let Some((_, dependent)) = dependents.first() {
            return Err(DdlError::DependencyError(format!(
                "cannot drop {desc} because other objects depend on it (extension {dependent} \
                 depends on extension {name})"
            )));
        }
        for &(classid, objid) in &owned {
            let Some(type_oid) = PgTypeOid::new(objid.get()).filter(|_| classid == PG_TYPE_RELID)
            else {
                continue;
            };
            let deps = TypeDependents::of(interp, type_oid);
            let outside = deps
                .relations
                .iter()
                .chain(&deps.typed_tables)
                .chain(&deps.views)
                .any(|r| !is_member(PG_CLASS_RELID, r.get()))
                || deps
                    .functions
                    .iter()
                    .any(|f| !is_member(PG_PROC_RELID, f.get()));
            if outside {
                let outside_relations: Vec<PgClassOid> = deps
                    .relations
                    .iter()
                    .copied()
                    .filter(|r| !is_member(PG_CLASS_RELID, r.get()))
                    .collect();
                let detail = column_dependent_detail(interp, &outside_relations, &deps.own_types)
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                return Err(DdlError::DependencyError(format!(
                    "cannot drop {desc} because other objects depend on it{detail}"
                )));
            }
        }
    }
    // A member schema (one the scripts created) goes last, with what is in
    // it: anything else there depends on it, as on any member.
    let member_schemas: Vec<PgNamespaceOid> = owned
        .iter()
        .filter(|(classid, _)| *classid == PG_NAMESPACE_RELID)
        .filter_map(|(_, objid)| PgNamespaceOid::new(objid.get()))
        .collect();
    if !cascade {
        for &nsoid in &member_schemas {
            let outside = schema_objects(interp, nsoid).into_iter().find(|a| {
                !is_member(a.classid, a.objid.get())
                    && super::depend::owning_extension(interp, *a).is_none()
            });
            if let Some(object) = outside {
                let schema = interp.namespace_name(nsoid).unwrap_or_default().to_owned();
                return Err(DdlError::DependencyError(format!(
                    "cannot drop {desc} because other objects depend on it ({} depends on \
                     schema {})",
                    super::depend::describe(interp, object),
                    typedpg_core::quote_identifier(&schema)
                )));
            }
        }
    }
    // A member wrapper's servers (and their user mappings and foreign
    // tables), which the analyzer keeps by name.
    for &(classid, objid) in &owned {
        if classid != super::depend::PG_FOREIGN_DATA_WRAPPER_RELID {
            continue;
        }
        if let Some(wrapper) = interp.foreign_data.wrapper_named(objid) {
            let servers = interp.foreign_data.servers_of(&wrapper);
            super::fdw::drop_servers(interp, &servers, true, cascade, &desc)?;
        }
    }
    // The objects marked DEPENDS ON EXTENSION go along too
    // (DEPENDENCY_AUTO_EXTENSION).
    let auto = super::depend::auto_extension_dependents(interp, ext_oid);
    let targets: Vec<super::depend::ObjectAddress> =
        together_targets.iter().chain(&auto).copied().collect();
    super::depend::with_drop_targets(targets.clone(), || {
        for member in &members {
            super::depend::drop_member_dependents(interp, *member, &desc, cascade)?;
        }
        for &object in &auto {
            super::depend::check_auto_extension_dependent(interp, object, &desc, cascade)?;
        }
        Ok::<(), DdlError>(())
    })?;
    super::depend::with_drop_targets(targets, || {
        for &object in &auto {
            super::depend::delete_auto_extension_dependent(interp, object)?;
        }
        Ok::<(), DdlError>(())
    })?;

    for (classid, objid) in owned {
        match classid {
            c if c == PG_TYPE_RELID => {
                // The type's columns elsewhere go too (CASCADE).
                if let Some(o) = PgTypeOid::new(objid.get()) {
                    drop_type_cascade(interp, o);
                }
                interp.remove_dependencies_of(PG_TYPE_RELID, objid);
                interp.remove_dependencies_on(PG_TYPE_RELID, objid);
            }
            c if c == PG_PROC_RELID => {
                if let Some(o) = PgProcOid::new(objid.get()) {
                    interp.remove_pg_proc(o);
                }
                interp.remove_dependencies_of(PG_PROC_RELID, objid);
                interp.remove_dependencies_on(PG_PROC_RELID, objid);
            }
            c if c == PG_CAST_RELID => {
                if let Some(o) = PgCastOid::new(objid.get()) {
                    interp.remove_pg_cast(o);
                }
                interp.remove_dependencies_of(PG_CAST_RELID, objid);
            }
            c if c == PG_OPERATOR_RELID => {
                if let Some(o) = PgOperatorOid::new(objid.get()) {
                    super::operators::remove_operator(interp, o);
                }
                interp.remove_dependencies_of(PG_OPERATOR_RELID, objid);
            }
            c if c == PG_CLASS_RELID => {
                if let Some(o) = PgClassOid::new(objid.get()) {
                    drop_relation_by_oid(interp, o);
                }
            }
            c if c == PG_NAMESPACE_RELID => {}
            _ => super::depend::delete_member(interp, classid, objid),
        }
    }
    for nsoid in member_schemas {
        let Some(schema) = interp.namespace_name(nsoid).map(str::to_owned) else {
            continue;
        };
        let node = ast::Node::String(typedpg_pg_query::ast::String { sval: schema }.into());
        drop_schema(interp, Some(&node), true, true)?;
        let objid = crate::oid::PgGenericOid::from_nonzero(nsoid.into_nonzero());
        interp.remove_dependencies_of(PG_NAMESPACE_RELID, objid);
    }

    interp.remove_pg_extension(ext_oid);
    let ext_obj = crate::oid::PgGenericOid::from_nonzero(ext_oid.into_nonzero());
    interp.remove_dependencies_of(PG_EXTENSION_RELID, ext_obj);
    interp.remove_dependencies_on(PG_EXTENSION_RELID, ext_obj);
    Ok(())
}

/// `DROP FUNCTION` / `DROP PROCEDURE` / `DROP ROUTINE`.
fn drop_function(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
    cascade: bool,
    expected_kind: ObjectType,
) -> Result<(), DdlError> {
    let Some(ast::Node::ObjectWithArgs(owa)) = obj_node else {
        return Ok(());
    };

    // LookupFuncWithArgs (parse_func.c): the argument types must resolve,
    // then the name + types pick exactly one routine, whose kind must match
    // the command.
    let Some(target) =
        super::functions::lookup_func_with_args(interp, expected_kind, owa, missing_ok)?
    else {
        return Ok(());
    };
    // RemoveObjects: DROP FUNCTION doesn't drop an aggregate.
    if expected_kind == ObjectType::ObjectFunction
        && interp.pg_proc.get(&target).map(|p| p.prokind)
            == Some(crate::pg_catalog::ProKind::Aggregate)
    {
        return Err(DdlError::UnsupportedDdl(format!(
            "\"{}\" is an aggregate function (Use DROP AGGREGATE to drop aggregate functions.)",
            owa.objname
                .iter()
                .filter_map(|n| node_string(n.as_ref()))
                .collect::<Vec<_>>()
                .join(".")
        )));
    }
    // A ROUTINE is described as what it is (getObjectDescription).
    let want_procedure = match expected_kind {
        ObjectType::ObjectRoutine => {
            interp.pg_proc.get(&target).map(|p| p.prokind)
                == Some(crate::pg_catalog::ProKind::Procedure)
        }
        kind => kind == ObjectType::ObjectProcedure,
    };
    let kind_word = if want_procedure {
        "procedure"
    } else {
        "function"
    };
    // getObjectDescription's `name(type,type)`.
    let signature = super::depend::function_signature(interp, target);
    let target = Some(target);

    if let Some(oid) = target {
        // findDependentObjects checks first that the routine may be
        // dropped at all: not a built-in one, nor part of another object
        // (an extension's member, a range type's constructor).
        let addr = super::depend::ObjectAddress::proc(oid);
        let desc = super::depend::describe(interp, addr);
        super::depend::check_not_owned(interp, addr, &desc)?;
        // A trigger depends on its function.
        let dependent_triggers = super::triggers::triggers_using_function(interp, oid);
        if let Some((relid, trigger)) = dependent_triggers.first()
            && !cascade
        {
            let table = interp
                .pg_class
                .get(relid)
                .map(|c| c.relname.clone())
                .unwrap_or_default();
            return Err(DdlError::DependencyError(format!(
                "cannot drop {kind_word} {signature} because other objects depend on it \
                 (trigger {trigger} on table {table} depends on {kind_word} {signature})"
            )));
        }
        for (relid, trigger) in dependent_triggers {
            if let Some(ts) = interp.triggers.get_mut(&relid) {
                let dropped = ts.iter().find(|t| t.name == trigger).map(|t| t.oid);
                ts.retain(|t| t.name != trigger);
                if let Some(oid) = dropped {
                    interp.remove_dependencies_of(super::depend::PG_TRIGGER_RELID, oid);
                }
                super::triggers::prune_trigger_constraints(interp, relid);
            }
        }
        // So does an event trigger.
        let event_triggers = super::event_triggers::event_triggers_using(interp, oid);
        if let Some(trigger) = event_triggers.first()
            && !cascade
        {
            return Err(DdlError::DependencyError(format!(
                "cannot drop {kind_word} {signature} because other objects depend on it \
                 (event trigger {trigger} depends on {kind_word} {signature})"
            )));
        }
        interp.event_triggers.retain(|(_, f)| *f != oid);
        let dependent_views = views::find_views_depending_on_function(interp, oid);
        if let Some(&view) = dependent_views.first()
            && !cascade
        {
            let kind = if want_procedure {
                "procedure"
            } else {
                "function"
            };
            let target = format!("{kind} {signature}");
            return Err(DdlError::DependencyError(format!(
                "cannot drop {target} because other objects depend on it ({})",
                view_dependent_detail(interp, view, &target),
            )));
        }
        // What else depends on it (operators, casts, aggregates, types,
        // defaults, SQL bodies, ...).
        super::depend::drop_dependents(interp, addr, &desc, cascade)?;
        if !dependent_views.is_empty() {
            views::drop_views(interp, &dependent_views);
        }
        interp.remove_pg_proc(oid);
        let obj = crate::oid::PgGenericOid::from_nonzero(oid.into_nonzero());
        interp.remove_dependencies_of(PG_PROC_RELID, obj);
        interp.remove_dependencies_on(PG_PROC_RELID, obj);
    }
    Ok(())
}

/// Comma-join schema-qualified names of the given view OIDs, for error
/// messages.
/// reportDependentObjects' DETAIL line for a view (its rule) depending on
/// `target`: `view v depends on function f(integer)`.
pub(crate) fn view_dependent_detail(interp: &PgCatalog, view: PgClassOid, target: &str) -> String {
    let kind = match interp.pg_class.get(&view).map(|c| c.relkind) {
        Some(RelKind::MaterializedView) => "materialized view",
        _ => "view",
    };
    format!(
        "{kind} {} depends on {target}",
        super::depend::relation_display_name(interp, view)
    )
}

/// DROP AGGREGATE.
fn drop_aggregate(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
    cascade: bool,
) -> Result<(), DdlError> {
    let Some(ast::Node::ObjectWithArgs(owa)) = obj_node else {
        return Ok(());
    };

    let name = owa
        .objname
        .last()
        .and_then(|n| node_string(n.as_ref()))
        .unwrap_or_default()
        .to_owned();
    let target = super::functions::lookup_func_with_args(
        interp,
        ObjectType::ObjectAggregate,
        owa,
        missing_ok,
    )?;
    let arg_oids: Vec<PgTypeOid> = target
        .and_then(|oid| interp.pg_proc.get(&oid))
        .map(|p| p.proargtypes.clone())
        .unwrap_or_default();

    if let Some(oid) = target {
        // findDependentObjects: a built-in aggregate, or an extension's,
        // can't be dropped on its own.
        let addr = super::depend::ObjectAddress::proc(oid);
        let desc = super::depend::describe(interp, addr);
        super::depend::check_not_owned(interp, addr, &desc)?;
        let dependent_views = views::find_views_depending_on_function(interp, oid);
        if let Some(&view) = dependent_views.first()
            && !cascade
        {
            // PG renders aggregate-with-deps errors using "function"
            // wording (aggregates live in `pg_proc` like ordinary functions
            // for dependency-tracking purposes).
            let target = format!("function {name}({})", format_arg_oids(&arg_oids, interp));
            return Err(DdlError::DependencyError(format!(
                "cannot drop {target} because other objects depend on it ({})",
                view_dependent_detail(interp, view, &target),
            )));
        }
        // What else depends on it (operators, casts, aggregates, types,
        // defaults, SQL bodies, ...).
        super::depend::drop_dependents(interp, addr, &desc, cascade)?;
        if !dependent_views.is_empty() {
            views::drop_views(interp, &dependent_views);
        }
        interp.remove_pg_proc(oid);
        let obj = crate::oid::PgGenericOid::from_nonzero(oid.into_nonzero());
        interp.remove_dependencies_of(PG_PROC_RELID, obj);
        interp.remove_dependencies_on(PG_PROC_RELID, obj);
    }
    Ok(())
}

/// DROP OPERATOR name(lefttype, righttype).
fn drop_operator(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
    cascade: bool,
) -> Result<(), DdlError> {
    let Some(ast::Node::ObjectWithArgs(owa)) = obj_node else {
        return Ok(());
    };

    let parts: Vec<String> = owa
        .objname
        .iter()
        .filter_map(|n| node_string(n.as_ref()))
        .map(|s| s.to_owned())
        .collect();
    let (schema_opt, op_name) = match parts.as_slice() {
        [name] => (None, name.clone()),
        [schema, name] => (Some(schema.clone()), name.clone()),
        _ => return Ok(()),
    };

    // LookupOperWithArgs: each operand type must exist (IF EXISTS: skip).
    if let Some(missing) = missing_operand_type(&owa.objargs, interp) {
        if missing_ok {
            return Ok(());
        }
        return Err(missing);
    }
    let (left_oid, right_oid) = parse_operator_arg_types(&owa.objargs, interp);
    let target = right_oid.and_then(|right_oid| {
        let matches = |o: &PgOperator| o.oprleft == left_oid && o.oprright == right_oid;
        find_operator(interp, schema_opt.as_deref(), &op_name, &matches)
    });

    if target.is_none() && !missing_ok {
        return Err(operator_not_found(interp, owa, left_oid, right_oid));
    }

    if let Some(oid) = target {
        let addr = super::depend::ObjectAddress::operator(oid);
        let desc = super::depend::describe(interp, addr);
        super::depend::check_not_owned(interp, addr, &desc)?;
        super::depend::drop_dependents(interp, addr, &desc, cascade)?;
        super::operators::remove_operator(interp, oid);
        let obj = crate::oid::PgGenericOid::from_nonzero(oid.into_nonzero());
        interp.remove_dependencies_of(PG_OPERATOR_RELID, obj);
        interp.remove_dependencies_on(PG_OPERATOR_RELID, obj);
    }
    Ok(())
}

/// The operator a `DROP OPERATOR name(left, right)` names, if it exists.
pub(crate) fn operator_target(
    interp: &PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
) -> Option<PgOperatorOid> {
    let Some(ast::Node::ObjectWithArgs(owa)) = obj_node else {
        return None;
    };
    let parts: Vec<&str> = owa
        .objname
        .iter()
        .filter_map(|n| node_string(n.as_ref()))
        .collect();
    let (schema, name) = match parts.as_slice() {
        [name] => (None, *name),
        [schema, name] => (Some(*schema), *name),
        _ => return None,
    };
    let (left, right) = parse_operator_arg_types(&owa.objargs, interp);
    let right = right?;
    find_operator(interp, schema, name, &|o: &PgOperator| {
        o.oprleft == left && o.oprright == right
    })
}

/// LookupOperWithArgs: the operator `obj_node` names, or PG's error when
/// it doesn't exist.
pub(crate) fn lookup_operator(
    interp: &PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
) -> Result<Option<PgOperatorOid>, DdlError> {
    if let Some(oid) = operator_target(interp, obj_node) {
        return Ok(Some(oid));
    }
    let Some(ast::Node::ObjectWithArgs(owa)) = obj_node else {
        return Ok(None);
    };
    if let Some(missing) = missing_operand_type(&owa.objargs, interp) {
        return Err(missing);
    }
    let (left, right) = parse_operator_arg_types(&owa.objargs, interp);
    Err(operator_not_found(interp, owa, left, right))
}

/// LookupOperName's error for an operator that doesn't exist: without a
/// right operand, that postfix operators are gone; otherwise op_error's
/// `operator does not exist` — the name as written, schema included
/// (NameListToString, unquoted), after the left operand's type for an
/// infix operator only.
fn operator_not_found(
    interp: &PgCatalog,
    owa: &typedpg_pg_query::ast::ObjectWithArgs,
    left: Option<PgTypeOid>,
    right: Option<PgTypeOid>,
) -> DdlError {
    let Some(right) = right else {
        return DdlError::Parse("postfix operators are not supported".into());
    };
    let names: Vec<String> = owa
        .objname
        .iter()
        .filter_map(|n| node_string(n.as_ref()))
        .map(str::to_owned)
        .collect();
    DdlError::DependencyError(format!(
        "operator does not exist: {}",
        super::operators::op_signature(interp, &names, left, right)
    ))
}

pub(crate) fn find_operator(
    snapshot: &PgCatalog,
    schema: Option<&str>,
    name: &str,
    matches: &dyn Fn(&PgOperator) -> bool,
) -> Option<PgOperatorOid> {
    // OpernameGetCandidates: the temporary schema only by its name.
    let candidate_schemas = snapshot.schemas_for_function_lookup(schema);
    for nsoid in candidate_schemas {
        if let Some(oids) = snapshot.operator_by_qname.get(&(nsoid, name.to_owned())) {
            for &oid in oids {
                if let Some(o) = snapshot.pg_operator.get(&oid)
                    && matches(o)
                {
                    return Some(oid);
                }
            }
        }
    }
    None
}

/// Parse `(left, right)` type OIDs from the two-element `objargs` of a
/// `DROP OPERATOR`. A `TypeName` with an empty `names` list stands for
/// `NONE`, indicating a prefix operator (no left operand).
/// The `type "x" does not exist` error for an operand type of a DROP /
/// ALTER OPERATOR that names no type (`NONE` aside).
fn missing_operand_type(
    objargs: &[Option<typedpg_pg_query::ast::Node>],
    snapshot: &PgCatalog,
) -> Option<DdlError> {
    objargs.iter().find_map(|n| match n.as_ref() {
        Some(ast::Node::TypeName(tn))
            if !tn.names.is_empty() && resolve_type_name(tn, snapshot).is_none() =>
        {
            // LookupTypeNameOid: a missing schema is reported as such.
            Some(
                super::util::lookup_type_name(tn, snapshot)
                    .err()
                    .unwrap_or_else(|| {
                        DdlError::TypeNotFound(format!(
                            "type \"{}\" does not exist",
                            super::util::type_name_to_string(tn)
                        ))
                    }),
            )
        }
        _ => None,
    })
}

fn parse_operator_arg_types(
    objargs: &[Option<typedpg_pg_query::ast::Node>],
    snapshot: &PgCatalog,
) -> (Option<PgTypeOid>, Option<PgTypeOid>) {
    let resolve = |n: Option<&typedpg_pg_query::ast::Node>| -> Option<PgTypeOid> {
        if let Some(ast::Node::TypeName(tn)) = n {
            if tn.names.is_empty() {
                return None;
            }
            return resolve_type_name(tn, snapshot);
        }
        None
    };

    match objargs {
        [l, r] => (resolve(l.as_ref()), resolve(r.as_ref())),
        [r] => (None, resolve(r.as_ref())),
        _ => (None, None),
    }
}

/// DROP CAST (source AS target).
fn drop_cast(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
    cascade: bool,
) -> Result<(), DdlError> {
    let items = match obj_node {
        Some(ast::Node::List(list)) => &list.items,
        _ => return Ok(()),
    };

    let (src_node, tgt_node) = match items.as_slice() {
        [s, t] => (s, t),
        _ => return Ok(()),
    };

    // get_object_address_type: typenameTypeId, whose error names the type
    // as written.
    let lookup = |n: Option<&typedpg_pg_query::ast::Node>| match n {
        Some(ast::Node::TypeName(tn)) => super::util::lookup_type_name(tn, interp).map(Some),
        _ => Ok(None),
    };
    let (src_oid, tgt_oid) = match (lookup(src_node.as_ref()), lookup(tgt_node.as_ref())) {
        (Ok(s), Ok(t)) => (s, t),
        (Err(e), _) | (_, Err(e)) => {
            if missing_ok {
                return Ok(());
            }
            return Err(e);
        }
    };
    let (Some(src), Some(tgt)) = (src_oid, tgt_oid) else {
        return Ok(());
    };

    let cast_oid = interp.catalog_cast(src, tgt);
    if cast_oid.is_none() && !missing_ok {
        return Err(DdlError::DependencyError(format!(
            "cast from type {} to type {} does not exist",
            format_type_for_message(interp, src),
            format_type_for_message(interp, tgt),
        )));
    }
    if let Some(oid) = cast_oid {
        let addr = super::depend::ObjectAddress::cast(oid);
        let desc = super::depend::describe(interp, addr);
        super::depend::check_not_owned(interp, addr, &desc)?;
        super::depend::drop_dependents(interp, addr, &desc, cascade)?;
        interp.remove_pg_cast(oid);
        let obj = crate::oid::PgGenericOid::from_nonzero(oid.into_nonzero());
        interp.remove_dependencies_of(PG_CAST_RELID, obj);
    }
    Ok(())
}

/// Format a list of argument OIDs as PG-aligned user-facing type names for
/// error messages — `int2 → smallint`, `int4 → integer`, etc. — so error
/// strings line up with PG's wire-protocol output.
fn format_arg_oids(oids: &[PgTypeOid], snapshot: &PgCatalog) -> String {
    oids.iter()
        .map(|oid| format_type_for_message(snapshot, *oid))
        .collect::<Vec<_>>()
        .join(", ")
}

/// DROP SCHEMA name [CASCADE | RESTRICT].
/// The objects in schema `nsoid` that pg_depend ties to it and the analyzer
/// addresses: its relations (not indexes, nor a composite type's
/// relation), types (not arrays nor row types), routines, operators,
/// collations, operator classes and families, and text search objects.
fn schema_objects(interp: &PgCatalog, nsoid: PgNamespaceOid) -> Vec<super::depend::ObjectAddress> {
    let relations = interp
        .pg_class
        .values()
        .filter(|c| {
            c.relnamespace == nsoid
                && !matches!(
                    c.relkind,
                    RelKind::Index | RelKind::PartitionedIndex | RelKind::CompositeType
                )
        })
        .map(|c| super::depend::ObjectAddress::relation(c.oid));
    let types = interp
        .pg_type
        .values()
        .filter(|t| {
            t.typnamespace == nsoid
                && (t.typrelid.is_none()
                    || t.typrelid
                        .and_then(|r| interp.pg_class.get(&r))
                        .map(|c| c.relkind)
                        == Some(RelKind::CompositeType))
                && !interp.pg_type.values().any(|e| e.typarray == Some(t.oid))
        })
        .map(|t| super::depend::ObjectAddress::type_(t.oid));
    let routines = interp
        .pg_proc
        .values()
        .filter(|p| p.pronamespace == nsoid)
        .map(|p| super::depend::ObjectAddress::proc(p.oid));
    let operators = interp
        .pg_operator
        .values()
        .filter(|o| o.oprnamespace == nsoid)
        .map(|o| super::depend::ObjectAddress::operator(o.oid));
    let collations = interp
        .pg_collation
        .values()
        .filter(|c| c.collnamespace == nsoid)
        .map(|c| {
            super::depend::ObjectAddress::new(
                crate::pg_catalog::PG_COLLATION_RELID,
                c.oid.into_nonzero(),
                0,
            )
        });
    let named = super::depend::named_objects(interp)
        .into_iter()
        .filter(|o| match o {
            super::depend::NamedObject::Opclass { namespace, .. }
            | super::depend::NamedObject::Opfamily { namespace, .. }
            | super::depend::NamedObject::TsObject { namespace, .. } => *namespace == nsoid,
            _ => false,
        })
        .filter_map(|o| super::depend::named_address_of(interp, &o));
    relations
        .chain(types)
        .chain(routines)
        .chain(operators)
        .chain(collations)
        .chain(named)
        .collect()
}

fn drop_schema(
    interp: &mut PgCatalog,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
    missing_ok: bool,
    cascade: bool,
) -> Result<(), DdlError> {
    let name = match obj_node {
        Some(ast::Node::String(s)) => s.sval.clone(),
        _ => return Ok(()),
    };

    // get_namespace_oid: the name as is — `pg_temp` is no alias of the
    // session's temporary schema here.
    let Some(nsoid) = Some(name.as_str())
        .filter(|&n| n != "pg_temp")
        .and_then(|n| interp.namespace_oid(n))
    else {
        if missing_ok {
            return Ok(());
        }
        return Err(DdlError::DependencyError(super::schema_not_exist_message(
            &name,
        )));
    };
    // findDependentObjects: a built-in schema (`pg_catalog`, `pg_toast`)
    // can't be dropped.
    if super::depend::is_pinned(super::depend::ObjectAddress::new(
        PG_NAMESPACE_RELID,
        nsoid.into_nonzero(),
        0,
    )) {
        return Err(DdlError::DependencyError(format!(
            "cannot drop schema {name} because it is required by the database system"
        )));
    }

    // A built-in conversion ALTER CONVERSION moved here depends on the
    // schema, but is pinned: findDependentObjects refuses it as it collects
    // the schema's objects, with or without CASCADE.
    for conversion in interp.conversions.iter().filter(|c| c.namespace == nsoid) {
        super::conversions::check_not_pinned(interp, conversion)?;
    }

    // Everything in the schema depends on it (DEPENDENCY_NORMAL): without
    // CASCADE any of it blocks the DROP.
    let has_objects = interp.pg_class.values().any(|c| c.relnamespace == nsoid)
        || interp.pg_type.values().any(|t| t.typnamespace == nsoid)
        || interp.pg_proc.values().any(|p| p.pronamespace == nsoid)
        || interp.pg_operator.values().any(|o| o.oprnamespace == nsoid)
        || interp
            .pg_collation
            .values()
            .any(|c| c.collnamespace == nsoid)
        || interp.pg_ts_objects.iter().any(|o| o.namespace == nsoid)
        || interp.pg_opclass.iter().any(|c| c.opcnamespace == nsoid)
        || interp.pg_opfamily.iter().any(|f| f.opfnamespace == nsoid)
        || interp.conversions.iter().any(|c| c.namespace == nsoid)
        || interp.statistics.iter().any(|s| s.namespace == nsoid);

    // The extensions in it, too (CreateExtensionInternal records it).
    let extensions: Vec<crate::oid::PgExtensionOid> = interp
        .pg_extension
        .values()
        .filter(|e| e.extnamespace == nsoid)
        .map(|e| e.oid)
        .collect();
    if (has_objects || !extensions.is_empty()) && !cascade {
        // The DETAIL names the oldest object in it (PG lists them in
        // pg_depend's order, creation order for the analyzer's OIDs) — an
        // extension's member as its extension (findDependentObjects).
        let addresses = schema_objects(interp, nsoid);
        let described = addresses.into_iter().map(|a| {
            let desc = match super::depend::owning_extension(interp, a) {
                Some(ext) => super::depend::describe_extension(interp, ext),
                None => super::depend::describe(interp, a),
            };
            (a.objid.get(), desc)
        });
        let extensions = extensions
            .iter()
            .map(|&e| (e.get(), super::depend::describe_extension(interp, e)));
        // getObjectDescription: qualified unless visible (the first of its
        // name along the search path).
        let path = interp.schemas_for_lookup(None);
        let shown =
            |name: &str, oid: u32, first: &dyn Fn(PgNamespaceOid) -> Option<u32>| match interp
                .namespace_name(nsoid)
            {
                Some(ns) if path.iter().find_map(|&p| first(p)) != Some(oid) => {
                    QualifiedName::new(ns, name).to_string()
                }
                _ => typedpg_core::quote_identifier(name),
            };
        let conversions = interp
            .conversions
            .iter()
            .filter(|c| c.namespace == nsoid)
            .map(|c| (c.oid.get(), super::conversions::describe(interp, c)));
        let statistics = interp
            .statistics
            .iter()
            .filter(|st| st.namespace == nsoid)
            .map(|st| {
                let first = |ns: PgNamespaceOid| {
                    interp
                        .statistics
                        .iter()
                        .find(|o| o.namespace == ns && o.name == st.name)
                        .map(|o| o.oid.get())
                };
                let oid = st.oid.get();
                (
                    oid,
                    format!("statistics object {}", shown(&st.name, oid, &first)),
                )
            });
        let detail = described
            .chain(extensions)
            .chain(conversions)
            .chain(statistics)
            .min_by_key(|(oid, _)| *oid)
            .map(|(_, desc)| format!(" ({desc} depends on schema {name})"))
            .unwrap_or_default();
        return Err(DdlError::DependencyError(format!(
            "cannot drop schema {name} because other objects depend on it{detail}"
        )));
    }
    // Objects outside it that refer to it (a `regnamespace` constant) need
    // CASCADE too — checked before anything goes.
    let ns_addr = super::depend::ObjectAddress::namespace(nsoid);
    let ns_desc = super::depend::describe(interp, ns_addr);
    if !cascade {
        super::depend::drop_dependents(interp, ns_addr, &ns_desc, false)?;
    }

    // CASCADE: everything in this schema goes, with what depends on it
    // wherever it is (findDependentObjects from the schema). An extension in
    // it goes whole, and so does one with a member in it (the member's
    // owning object is deleted instead).
    let mut owners: Vec<crate::oid::PgExtensionOid> = extensions;
    for addr in schema_objects(interp, nsoid) {
        if let Some(ext) = super::depend::owning_extension(interp, addr)
            && !owners.contains(&ext)
        {
            owners.push(ext);
        }
    }
    owners.sort();
    for ext in owners {
        if interp.pg_extension.contains_key(&ext) {
            drop_extension_oid(interp, ext, true)?;
        }
    }
    let mut class_oids: Vec<PgClassOid> = interp
        .pg_class
        .values()
        .filter(|c| c.relnamespace == nsoid)
        .map(|c| c.oid)
        .collect();
    class_oids.sort();
    for &class_oid in &class_oids {
        let Some(relkind) = interp.pg_class.get(&class_oid).map(|c| c.relkind) else {
            continue;
        };
        let kind = match relkind {
            // An index goes with its table, a composite type's relation
            // with its type.
            RelKind::Index | RelKind::PartitionedIndex | RelKind::CompositeType => continue,
            RelKind::View => "view",
            RelKind::MaterializedView => "materialized view",
            RelKind::Sequence => "sequence",
            RelKind::ForeignTable => "foreign table",
            _ => "table",
        };
        // A relation that is part of another object (an identity column's
        // sequence) goes with it.
        let addr = super::depend::ObjectAddress::relation(class_oid);
        if super::depend::check_not_owned(interp, addr, "").is_err() {
            continue;
        }
        drop_relation_oid(interp, class_oid, kind, true, &class_oids, None)?;
    }
    // What is left belonged to something else in the schema (an identity
    // column's sequence, an index of a table) or to an extension.
    for &class_oid in &class_oids {
        if interp
            .pg_class
            .get(&class_oid)
            .is_some_and(|c| c.relkind != RelKind::CompositeType)
        {
            drop_relation_by_oid(interp, class_oid);
        }
    }

    let type_oids: Vec<PgTypeOid> = interp
        .pg_type
        .values()
        .filter(|t| t.typnamespace == nsoid)
        .map(|t| t.oid)
        .collect();
    for type_oid in type_oids {
        // A type's columns in tables of other schemas go too (CASCADE).
        drop_type_cascade(interp, type_oid);
        let obj = crate::oid::PgGenericOid::from_nonzero(type_oid.into_nonzero());
        interp.remove_dependencies_of(PG_TYPE_RELID, obj);
        interp.remove_dependencies_on(PG_TYPE_RELID, obj);
    }

    let proc_oids: Vec<PgProcOid> = interp
        .pg_proc
        .values()
        .filter(|p| p.pronamespace == nsoid)
        .map(|p| p.oid)
        .collect();
    for proc_oid in proc_oids {
        let addr = super::depend::ObjectAddress::proc(proc_oid);
        if super::depend::object_exists(interp, addr) {
            super::depend::cascade_delete(interp, addr)?;
        }
    }

    let op_oids: Vec<PgOperatorOid> = interp
        .pg_operator
        .values()
        .filter(|o| o.oprnamespace == nsoid)
        .map(|o| o.oid)
        .collect();
    for op_oid in op_oids {
        let addr = super::depend::ObjectAddress::operator(op_oid);
        if super::depend::object_exists(interp, addr) {
            super::depend::cascade_delete(interp, addr)?;
        }
    }

    let collation_oids: Vec<crate::oid::PgCollationOid> = interp
        .pg_collation
        .values()
        .filter(|c| c.collnamespace == nsoid)
        .map(|c| c.oid)
        .collect();
    for collation in collation_oids {
        super::collations::drop_collation_oid(interp, collation, true)?;
    }

    // Operator classes and families, text search objects: what depends on
    // them goes too.
    let named: Vec<super::depend::ObjectAddress> = interp
        .pg_opclass
        .iter()
        .filter(|c| c.opcnamespace == nsoid)
        .map(|c| super::depend::NamedObject::Opclass {
            name: c.opcname.clone(),
            namespace: c.opcnamespace,
            method: c.opcmethod.clone(),
        })
        .chain(
            interp
                .pg_opfamily
                .iter()
                .filter(|f| f.opfnamespace == nsoid)
                .map(|f| super::depend::NamedObject::Opfamily {
                    name: f.opfname.clone(),
                    namespace: f.opfnamespace,
                    method: f.opfmethod.clone(),
                }),
        )
        .chain(
            interp
                .pg_ts_objects
                .iter()
                .filter(|o| o.namespace == nsoid)
                .map(|o| super::depend::NamedObject::TsObject {
                    kind: o.kind.clone(),
                    name: o.name.clone(),
                    namespace: o.namespace,
                }),
        )
        .filter_map(|o| super::depend::named_address_of(interp, &o))
        .collect();
    for addr in named {
        if super::depend::object_exists(interp, addr) {
            super::depend::cascade_delete(interp, addr)?;
        }
    }
    interp.pg_ts_objects.retain(|o| o.namespace != nsoid);
    interp.conversions.retain(|c| c.namespace != nsoid);
    interp.statistics.retain(|s| s.namespace != nsoid);

    // What refers to the schema itself.
    super::depend::drop_dependents(interp, ns_addr, &ns_desc, true)?;

    // Its publications' FOR TABLES IN SCHEMA entries
    // (pg_publication_namespace, an auto dependency) go; the publications
    // stay.
    for publication in &mut interp.publications {
        publication.forget_schema(nsoid);
    }

    interp.search_path.retain(|&s| s != nsoid);
    interp.remove_pg_namespace(nsoid);
    let ns_obj = crate::oid::PgGenericOid::from_nonzero(nsoid.into_nonzero());
    interp.remove_dependencies_of(PG_NAMESPACE_RELID, ns_obj);
    interp.remove_dependencies_on(PG_NAMESPACE_RELID, ns_obj);
    Ok(())
}
