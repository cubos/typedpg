//! FOREIGN KEY constraints: `ATAddForeignKeyConstraint` (tablecmds.c),
//! which both CREATE TABLE (through transformFKConstraints) and ALTER TABLE
//! ADD CONSTRAINT reach — including PG 18's temporal foreign keys (`PERIOD`
//! on the last column of each side, referencing a WITHOUT OVERLAPS key).

use super::*;

/// The built-in btree operator families with cross-type equality: a
/// foreign key may pair any two of a family's types (`get_opfamily_member`
/// finds an `=` taking the referenced column's opclass type and the
/// referencing column's type).
const BTREE_CROSS_TYPE_FAMILIES: &[&[PgTypeOid]] = {
    use crate::pg_catalog::oid;
    &[
        &[oid::INT2, oid::INT4, oid::INT8],
        &[oid::FLOAT4, oid::FLOAT8],
        &[oid::DATE, oid::TIMESTAMP, oid::TIMESTAMPTZ],
        &[oid::TEXT, oid::NAME],
    ]
};

/// Resolve a list of column names of `relid` (transformColumnNameList).
fn column_attnums(
    interp: &PgCatalog,
    relid: PgClassOid,
    names: &[String],
) -> Result<Vec<(i16, PgTypeOid)>, DdlError> {
    names
        .iter()
        .enumerate()
        .map(|(i, name)| match interp.attribute_by_name(relid, name) {
            // transformColumnNameList: at most INDEX_MAX_KEYS columns.
            Some(_) if i >= crate::ddl::indexes::INDEX_MAX_KEYS => {
                Err(DdlError::UnsupportedDdl(format!(
                    "cannot have more than {} keys in a foreign key",
                    crate::ddl::indexes::INDEX_MAX_KEYS
                )))
            }
            Some(a) => Ok((a.attnum, a.atttypid)),
            None if crate::pg_catalog::SYSTEM_COLUMNS
                .iter()
                .any(|(n, ..)| *n == name) =>
            {
                Err(DdlError::Parse(
                    "system columns cannot be used in foreign keys".into(),
                ))
            }
            None => Err(DdlError::Parse(format!(
                "column \"{name}\" referenced in foreign key constraint does not exist"
            ))),
        })
        .collect()
}

fn node_names(nodes: &[Option<typedpg_pg_query::ast::Node>]) -> Vec<String> {
    nodes
        .iter()
        .filter_map(|n| crate::ddl::util::node_string(n.as_ref()))
        .map(str::to_owned)
        .collect()
}

/// The unique index the referenced columns name
/// (transformFkeyCheckAttrs): as many key columns, the same set — the
/// PERIOD column last in a temporal one — unique (or, for a temporal
/// foreign key, an exclusion index), not partial, no expressions, not
/// deferrable. Returns whether it is a WITHOUT OVERLAPS index.
fn check_referenced_attrs(
    interp: &PgCatalog,
    target: PgClassOid,
    target_name: &str,
    attnums: &[i16],
    with_period: bool,
) -> Result<(bool, Option<PgClassOid>), DdlError> {
    for (i, a) in attnums.iter().enumerate() {
        if attnums[i + 1..].contains(a) {
            return Err(DdlError::Parse(
                "foreign key referenced-columns list must not contain duplicates".into(),
            ));
        }
    }
    let wanted: std::collections::BTreeSet<i16> = attnums.iter().copied().collect();
    // transformFkeyCheckAttrs: invalid indexes are out.
    let mut indexes: Vec<&PgIndex> = interp
        .pg_index
        .values()
        .filter(|i| i.indrelid == target && !interp.invalid_indexes.contains(&i.indexrelid))
        .collect();
    indexes.sort_by_key(|i| crate::ddl::indexes::index_order(interp, i.indexrelid));
    let mut found_deferrable = false;
    for index in indexes {
        let key = key_columns(index);
        if key.len() != attnums.len()
            || !(if with_period {
                index.indisexclusion
            } else {
                index.indisunique
            })
            || index.indpred.is_some()
            || !index.indexprs.is_empty()
            || key
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                != wanted
        {
            continue;
        }
        // The last attribute of the index must be the PERIOD part.
        if with_period && key.last() != attnums.last() {
            continue;
        }
        if interp.nonimmediate_indexes.contains(&index.indexrelid) {
            found_deferrable = true;
            continue;
        }
        return Ok((index.indisexclusion, Some(index.indexrelid)));
    }
    // Constraint-backed keys, for catalogs whose constraints carry no
    // pg_index row — never one whose index is invalid (an ON ONLY
    // partitioned key whose partitions lack theirs), skipped above.
    if !with_period
        && !found_deferrable
        && interp.pg_constraint.values().any(|c| {
            c.conrelid == target
                && matches!(c.contype, ConType::PrimaryKey | ConType::Unique)
                && !c.conperiod
                && !interp.constraint_index_invalid(c)
                && c.conkey
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                    == wanted
        })
    {
        return Ok((false, None));
    }
    Err(if found_deferrable {
        DdlError::Parse(format!(
            "cannot use a deferrable unique constraint for referenced table \"{target_name}\""
        ))
    } else {
        DdlError::DependencyError(format!(
            "there is no unique constraint matching given keys for referenced table \
             \"{target_name}\""
        ))
    })
}

/// Whether a referencing column of type `fktype` can reference one of type
/// `pktype` through the referenced index's operator class (a temporal
/// key's index is a GiST one, `gist`) — for the `PERIOD` column or a
/// polymorphic opclass, only the same type (both must resolve the
/// polymorphic input alike); otherwise a cross-type member of a btree
/// family or implicit casts of both types to the opclass type (btree_gist's
/// families have no cross-type members, so `int4` references an `int8`
/// temporal key through the cast to `int8`, as in PG).
pub(super) fn fk_types_compatible(
    interp: &PgCatalog,
    pktype: PgTypeOid,
    fktype: PgTypeOid,
    gist: bool,
    period: bool,
) -> bool {
    let pkbase = interp.unwrap_domain(pktype);
    let fkbase = interp.unwrap_domain(fktype);
    if pkbase == fkbase {
        return true;
    }
    if period {
        return false;
    }
    let am = if gist { "gist" } else { "btree" };
    let Some(opcintype) = crate::ddl::opclass::default_opclass_intype(interp, pkbase, am) else {
        return false;
    };
    if interp
        .pg_type
        .get(&opcintype)
        .is_some_and(|t| t.typtype == TypType::Pseudo)
    {
        return false;
    }
    if !gist
        && BTREE_CROSS_TYPE_FAMILIES
            .iter()
            .any(|family| family.contains(&opcintype) && family.contains(&fkbase))
    {
        return true;
    }
    use crate::coerce::{CoercionContext, can_coerce};
    can_coerce(pktype, opcintype, CoercionContext::Implicit, interp)
        && can_coerce(fktype, opcintype, CoercionContext::Implicit, interp)
}

/// ATAddForeignKeyConstraint: validate FOREIGN KEY `c` of `relid` over
/// the local columns `fk_names` and record it. `created` is CREATE TABLE's
/// case, where the constraint is valid unless NOT ENFORCED.
pub(super) fn add_foreign_key(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    c: &typedpg_pg_query::ast::Constraint,
    fk_names: &[String],
    default_name: ConName,
    created: bool,
    recurse: bool,
) -> Result<(), DdlError> {
    let relname = relname_of(interp, relid);
    // ATExecAddConstraint: an explicit name must be free on the table —
    // CREATE TABLE's foreign keys are added after its other constraints.
    if !c.conname.is_empty()
        && interp
            .pg_constraint
            .values()
            .any(|x| x.conrelid == relid && x.conname == c.conname)
    {
        return Err(DdlError::DuplicateObject(format!(
            "constraint \"{}\" for relation \"{relname}\" already exists",
            c.conname
        )));
    }
    let conname = ConName::from_explicit(&c.conname, default_name).resolve(interp, relid);

    // The referenced table.
    let pkrv = c
        .pktable
        .as_ref()
        .ok_or_else(|| DdlError::Parse(format!("FOREIGN KEY on {relname} without REFERENCES")))?;
    let (target_schema, target_name) = range_var_names(pkrv, interp);
    // table_openrv's RangeVarGetRelid: a qualified name's schema must exist.
    if !pkrv.schemaname.is_empty() {
        crate::ddl::util::existing_namespace(interp, &target_schema)?;
    }
    let target = interp
        .namespace_oid(&target_schema)
        .and_then(|ns| {
            interp
                .class_by_qname
                .get(&(ns, target_name.clone()))
                .copied()
        })
        .ok_or_else(|| {
            let shown = if pkrv.schemaname.is_empty() {
                target_name.clone()
            } else {
                QualifiedName::new(&target_schema, &target_name).to_string()
            };
            DdlError::TableNotFound(format!(
                "relation \"{shown}\" does not exist (referenced by foreign key constraint \
                 \"{conname}\")"
            ))
        })?;
    // ATAddForeignKeyConstraint opens the referenced relation with
    // table_openrv.
    crate::ddl::util::table_open_check(interp, target, &pkrv.relname)?;
    if !recurse && interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Partitioned) {
        return Err(DdlError::Parse(format!(
            "cannot use ONLY for foreign key on partitioned table \"{relname}\" referencing \
             relation \"{target_name}\""
        )));
    }
    if !matches!(
        interp.pg_class.get(&target).map(|c| c.relkind),
        Some(RelKind::Table | RelKind::Partitioned)
    ) {
        return Err(DdlError::Parse(format!(
            "referenced relation \"{target_name}\" is not a table"
        )));
    }
    // ATAddForeignKeyConstraint: nor a system catalog.
    crate::ddl::util::check_not_system_class(interp, target)?;
    check_fk_persistence(interp, relid, c)?;

    // The referencing columns.
    let fk = column_attnums(interp, relid, fk_names)?;
    let with_period = c.fk_with_period || c.pk_with_period;
    if with_period && !c.fk_with_period {
        return Err(DdlError::Parse(
            "foreign key uses PERIOD on the referenced table but not the referencing table".into(),
        ));
    }
    // validateFkOnDeleteSetColumns.
    for col in node_names(&c.fk_del_set_cols) {
        column_attnums(interp, relid, std::slice::from_ref(&col))?;
        if !fk_names.contains(&col) {
            return Err(DdlError::Parse(format!(
                "column \"{col}\" referenced in ON DELETE SET action must be part of foreign key"
            )));
        }
    }

    // The referenced columns: the primary key's, or the named ones.
    let pk_names_given = node_names(&c.pk_attrs);
    // The referenced index (`conindid`): the primary key's, or the first by
    // OID matching the named columns (transformFkeyCheckAttrs).
    let conindid: Option<PgClassOid>;
    let (pk, pk_names, pk_has_without_overlaps) = if pk_names_given.is_empty() {
        // transformFkeyGetPrimaryKey.
        let mut primaries: Vec<&PgIndex> = interp
            .pg_index
            .values()
            .filter(|i| {
                i.indrelid == target
                    && i.indisprimary
                    && !interp.invalid_indexes.contains(&i.indexrelid)
            })
            .collect();
        primaries.sort_by_key(|i| i.indexrelid);
        conindid = primaries.first().map(|i| i.indexrelid);
        let (attnums, without_overlaps) = match primaries.first() {
            Some(index) => {
                if interp.nonimmediate_indexes.contains(&index.indexrelid) {
                    return Err(DdlError::Parse(format!(
                        "cannot use a deferrable primary key for referenced table \
                         \"{target_name}\""
                    )));
                }
                (key_columns(index).to_vec(), index.indisexclusion)
            }
            None => match interp.pg_constraint.values().find(|x| {
                x.conrelid == target
                    && x.contype == ConType::PrimaryKey
                    && !interp.constraint_index_invalid(x)
            }) {
                Some(pkc) => (pkc.conkey.clone(), pkc.conperiod),
                None => {
                    return Err(DdlError::DependencyError(format!(
                        "there is no primary key for referenced table \"{target_name}\""
                    )));
                }
            },
        };
        if without_overlaps && !c.fk_with_period {
            return Err(DdlError::Parse(
                "foreign key uses PERIOD on the referenced table but not the referencing table"
                    .into(),
            ));
        }
        let attrs = interp.attributes_of(target);
        let typed: Vec<(i16, PgTypeOid)> = attnums
            .iter()
            .map(|&an| {
                let t = attrs
                    .iter()
                    .find(|a| a.attnum == an)
                    .map_or(crate::pg_catalog::oid::UNKNOWN, |a| a.atttypid);
                (an, t)
            })
            .collect();
        let names: Vec<String> = attnums
            .iter()
            .map(|&an| {
                attrs
                    .iter()
                    .find(|a| a.attnum == an)
                    .map(|a| a.attname.clone())
                    .unwrap_or_default()
            })
            .collect();
        (typed, names, without_overlaps)
    } else {
        let typed = column_attnums(interp, target, &pk_names_given)?;
        if with_period && !c.pk_with_period {
            return Err(DdlError::Parse(
                "foreign key uses PERIOD on the referencing table but not the referenced table"
                    .into(),
            ));
        }
        let attnums: Vec<i16> = typed.iter().map(|(an, _)| *an).collect();
        let (without_overlaps, index) =
            check_referenced_attrs(interp, target, &target_name, &attnums, with_period)?;
        conindid = index;
        (typed, pk_names_given, without_overlaps)
    };
    if pk_has_without_overlaps && !with_period {
        return Err(DdlError::Parse(
            "foreign key must use PERIOD when referencing a primary key using WITHOUT OVERLAPS"
                .into(),
        ));
    }

    let fk_attnums: Vec<i16> = fk.iter().map(|(an, _)| *an).collect();
    check_fk_generated_columns(interp, relid, c, &fk_attnums)?;

    // Some actions are unsupported for foreign keys using PERIOD.
    if c.fk_with_period {
        if matches!(c.fk_upd_action.as_str(), "r" | "c" | "n" | "d") {
            return Err(DdlError::UnsupportedDdl(
                "unsupported ON UPDATE action for foreign key constraint using PERIOD".into(),
            ));
        }
        if matches!(c.fk_del_action.as_str(), "r" | "c" | "n" | "d") {
            return Err(DdlError::UnsupportedDdl(
                "unsupported ON DELETE action for foreign key constraint using PERIOD".into(),
            ));
        }
    }

    if fk.len() != pk.len() {
        return Err(DdlError::Parse(
            "number of referencing and referenced columns for foreign key disagree".into(),
        ));
    }
    // The equality (or, for the PERIOD column, overlaps) operators: a
    // temporal key's index is a GiST one.
    for (i, ((fkattnum, fktype), (pkattnum, pktype))) in fk.iter().zip(&pk).enumerate() {
        let period = pk_has_without_overlaps && i + 1 == fk.len();
        if !fk_types_compatible(interp, *pktype, *fktype, pk_has_without_overlaps, period) {
            return Err(DdlError::DependencyError(format!(
                "foreign key constraint \"{conname}\" cannot be implemented (Key columns \
                 \"{}\" of the referencing table and \"{}\" of the referenced table are of \
                 incompatible types: {} and {}.)",
                fk_names[i],
                pk_names[i],
                format_type_for_message(interp, *fktype),
                format_type_for_message(interp, *pktype)
            )));
        }
        // Different collations need both to be deterministic: equality
        // must mean the same on both sides.
        let collation = |rel: PgClassOid, attnum: i16| {
            interp
                .attributes_of(rel)
                .iter()
                .find(|a| a.attnum == attnum)
                .and_then(|a| a.attcollation)
                .and_then(|c| interp.pg_collation.get(&c))
        };
        if let (Some(fkcoll), Some(pkcoll)) =
            (collation(relid, *fkattnum), collation(target, *pkattnum))
            && fkcoll.oid != pkcoll.oid
            && (!fkcoll.collisdeterministic || !pkcoll.collisdeterministic)
        {
            return Err(DdlError::DependencyError(format!(
                "foreign key constraint \"{conname}\" cannot be implemented (Key columns \
                 \"{}\" of the referencing table and \"{}\" of the referenced table have \
                 incompatible collations: \"{}\" and \"{}\".  If either collation is \
                 nondeterministic, then both collations have to be the same.)",
                fk_names[i], pk_names[i], fkcoll.collname, pkcoll.collname
            )));
        }
    }

    // addFkRecurseReferencing opens each partition of the referencing table
    // to clone the key into it, and CheckTableNotInUse refuses the one the
    // key references, already open as the referenced table.
    if target != relid
        && interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Partitioned)
        && super::inherit::all_inheritors(interp, relid).contains(&target)
    {
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot ALTER TABLE \"{}\" because it is being used by active queries in this \
             session",
            relname_of(interp, target)
        )));
    }
    let oid = emit_constraint_with_backing_index(
        interp,
        relid,
        conname.clone(),
        ConType::ForeignKey,
        fk_attnums,
        Some(target),
        pk.iter().map(|(an, _)| *an).collect(),
        false,
        Vec::new(),
        with_period,
        false,
        None,
    )?;
    if let Some(row) = interp.pg_constraint.get_mut(&oid) {
        row.conenforced = c.is_enforced;
        // transformFKConstraints: CREATE TABLE's foreign keys are valid
        // unless NOT ENFORCED.
        row.convalidated = if created {
            c.is_enforced
        } else {
            c.initially_valid
        };
    }
    let mut details = FkDetails::of(c);
    details.index = conindid;
    interp.fk_details.insert(oid, details);
    // ATAddForeignKeyConstraint: the referenced side first, then the
    // referencing one.
    recurse_referenced(interp, oid, &conname)?;
    recurse_referencing(interp, relid, oid, Some(&conname))
}

/// addFkRecurseReferenced: a foreign key referencing a partitioned table
/// gets one more `pg_constraint` row per referenced partition (and theirs,
/// recursively) — on the referencing relation, pointing at the partition,
/// derived from the row pointing at its parent. `base` is the name the
/// rows are named after.
fn recurse_referenced(
    interp: &mut PgCatalog,
    con: PgConstraintOid,
    base: &str,
) -> Result<(), DdlError> {
    let Some(pkrel) = interp.pg_constraint.get(&con).and_then(|c| c.confrelid) else {
        return Ok(());
    };
    if interp.pg_class.get(&pkrel).map(|c| c.relkind) != Some(RelKind::Partitioned) {
        return Ok(());
    }
    for part in super::partbound::partition_desc_order(interp, pkrel) {
        add_referenced_partition_row(interp, con, part, base)?;
    }
    Ok(())
}

/// addFkConstraint (referenced side) for partition `part` of the table
/// `parent_con` references, then its partitions.
fn add_referenced_partition_row(
    interp: &mut PgCatalog,
    parent_con: PgConstraintOid,
    part: PgClassOid,
    base: &str,
) -> Result<(), DdlError> {
    let Some(parent) = interp.pg_constraint.get(&parent_con).cloned() else {
        return Ok(());
    };
    let Some(pkrel) = parent.confrelid else {
        return Ok(());
    };
    // The referenced columns, by name in the partition.
    let pk_attrs = interp.attributes_of(pkrel).to_vec();
    let confkey: Vec<i16> = parent
        .confkey
        .iter()
        .filter_map(|an| pk_attrs.iter().find(|a| a.attnum == *an))
        .filter_map(|a| interp.attribute_by_name(part, &a.attname).map(|p| p.attnum))
        .collect();
    let name = derived_fk_name(interp, parent.conrelid, base);
    let oid = PgConstraintOid::from_nonzero(interp.alloc_oid()?);
    interp.insert_pg_constraint(PgConstraint {
        oid,
        conname: name,
        conrelid: parent.conrelid,
        contype: ConType::ForeignKey,
        conkey: parent.conkey.clone(),
        confrelid: Some(part),
        confkey,
        conislocal: false,
        coninhcount: 1,
        conenforced: parent.conenforced,
        convalidated: parent.convalidated,
        connoinherit: false,
        conperiod: parent.conperiod,
    });
    if let Some(mut details) = interp.fk_details.get(&parent_con).cloned() {
        details.parent = Some(parent_con);
        details.index = details.index.and_then(|index| {
            interp
                .index_parents
                .iter()
                .find(|(child, p)| {
                    **p == index
                        && interp
                            .pg_index
                            .get(child)
                            .is_some_and(|i| i.indrelid == part)
                })
                .map(|(child, _)| *child)
        });
        interp.fk_details.insert(oid, details);
    }
    recurse_referenced(interp, oid, base)
}

/// ATPostAlterTypeCleanup re-creates the foreign keys reading a retyped
/// column (`attnum` of `relid`), on either side, from their definition —
/// which names the referenced columns: each picks its index anew, the first
/// unique one over them in (the rebuilt indexes') OID order
/// (transformFkeyCheckAttrs), and its clones and rows for referenced
/// partitions follow.
pub(crate) fn repick_indexes_after_retype(interp: &mut PgCatalog, relid: PgClassOid, attnum: i16) {
    let fks: Vec<PgConstraint> = interp
        .pg_constraint
        .values()
        .filter(|c| {
            c.contype == ConType::ForeignKey
                && fk_parent(interp, c.oid).is_none()
                && ((c.confrelid == Some(relid) && c.confkey.contains(&attnum))
                    || (c.conrelid == relid && c.conkey.contains(&attnum)))
        })
        .cloned()
        .collect();
    for fk in fks {
        let Some(target) = fk.confrelid else {
            continue;
        };
        let wanted: std::collections::BTreeSet<i16> = fk.confkey.iter().copied().collect();
        let mut indexes: Vec<&PgIndex> = interp
            .pg_index
            .values()
            .filter(|i| {
                i.indrelid == target
                    && i.indisunique
                    && !i.indisexclusion
                    && i.indpred.is_none()
                    && i.indexprs.is_empty()
                    && !interp.invalid_indexes.contains(&i.indexrelid)
                    && !interp.nonimmediate_indexes.contains(&i.indexrelid)
                    && key_columns(i)
                        .iter()
                        .copied()
                        .collect::<std::collections::BTreeSet<_>>()
                        == wanted
            })
            .collect();
        indexes.sort_by_key(|i| crate::ddl::indexes::index_order(interp, i.indexrelid));
        let Some(index) = indexes.first().map(|i| i.indexrelid) else {
            continue;
        };
        set_fk_index(interp, fk.oid, index);
    }
}

/// Record `index` as the referenced index of key `con`, and the matching
/// one on each row derived from it (its clones', or a referenced
/// partition's copy).
fn set_fk_index(interp: &mut PgCatalog, con: PgConstraintOid, index: PgClassOid) {
    if let Some(d) = interp.fk_details.get_mut(&con) {
        d.index = Some(index);
    }
    let parent_target = interp.pg_constraint.get(&con).and_then(|c| c.confrelid);
    for clone in fk_clones(interp, con) {
        let target = interp.pg_constraint.get(&clone).and_then(|c| c.confrelid);
        let child_index = if target == parent_target {
            Some(index)
        } else {
            interp
                .index_parents
                .iter()
                .find(|(child, p)| {
                    **p == index
                        && interp
                            .pg_index
                            .get(child)
                            .is_some_and(|i| Some(i.indrelid) == target)
                })
                .map(|(child, _)| *child)
        };
        if let Some(child_index) = child_index {
            set_fk_index(interp, clone, child_index);
        }
    }
}

/// addFkConstraint's name for a derived row: `base` unless the relation
/// already has a constraint so named, else ChooseConstraintName(base, NULL,
/// "") — `base_1`, `base_2`, … the first no constraint in the namespace
/// has.
fn derived_fk_name(interp: &PgCatalog, relid: PgClassOid, base: &str) -> String {
    let on_rel = interp
        .pg_constraint
        .values()
        .any(|c| c.conrelid == relid && c.conname == base);
    if !on_rel {
        return base.to_owned();
    }
    let nsoid = interp.pg_class.get(&relid).map(|c| c.relnamespace);
    let taken = |name: &str| {
        interp.pg_constraint.values().any(|c| {
            c.conname == name && interp.pg_class.get(&c.conrelid).map(|r| r.relnamespace) == nsoid
        })
    };
    (1..)
        .map(|pass| crate::ddl::util::make_object_name(base, "", &pass.to_string()))
        .find(|name| !taken(name))
        .unwrap_or_else(|| base.to_owned())
}

/// CloneFkReferenced: a new partition of a referenced partitioned table
/// gets a derived row for every foreign key referencing that table (not
/// for one whose parent row does too — it arrives through the parent).
fn clone_referenced_fks(
    interp: &mut PgCatalog,
    parent: PgClassOid,
    part: PgClassOid,
) -> Result<(), DdlError> {
    let mut fks: Vec<PgConstraint> = interp
        .pg_constraint
        .values()
        .filter(|c| c.contype == ConType::ForeignKey && c.confrelid == Some(parent))
        .cloned()
        .collect();
    // Known limitation: CloneFkReferenced finds these by a heap scan of
    // pg_constraint (no index on confrelid), in its physical order, where an
    // UPDATE of a row (ALTER CONSTRAINT, VALIDATE, a rename) moves it to the
    // end; OID order is creation order. When two of them share a name
    // (`f` on t and on u, both referencing the table), their rows for the
    // new partition may get swapped `name_N` numbers. Modelling heap order
    // would mean tracking a position bumped by every write to a
    // constraint row.
    fks.sort_by_key(|c| c.oid);
    let oids: Vec<PgConstraintOid> = fks.iter().map(|c| c.oid).collect();
    for fk in fks {
        let parent_cloned = interp
            .fk_details
            .get(&fk.oid)
            .and_then(|d| d.parent)
            .is_some_and(|p| oids.contains(&p));
        if !parent_cloned {
            add_referenced_partition_row(interp, fk.oid, part, &fk.conname)?;
        }
    }
    Ok(())
}

/// What `pg_constraint` keeps of a foreign key beyond [`PgConstraint`]:
/// its actions, match type and deferrability (`confupdtype`,
/// `confdeltype`, `confmatchtype`, `condeferrable`, `condeferred`) and the
/// constraint of the partitioned table it was cloned from (`conparentid`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FkDetails {
    upd_action: String,
    del_action: String,
    match_type: String,
    deferrable: bool,
    initdeferred: bool,
    pub(crate) parent: Option<PgConstraintOid>,
    /// `conindid`: the referenced table's unique index the key relies on
    /// (and depends on), chosen when it was created; a clone's is its
    /// parent's, a row derived for a referenced partition the partition's
    /// copy of it. `None` for a catalog without index rows.
    pub(crate) index: Option<PgClassOid>,
}

impl FkDetails {
    /// `condeferrable`.
    pub(crate) fn deferrable(&self) -> bool {
        self.deferrable
    }

    /// `condeferred`.
    pub(crate) fn initdeferred(&self) -> bool {
        self.initdeferred
    }

    /// Set `condeferrable` and `condeferred`.
    pub(crate) fn set_deferrability(&mut self, deferrable: bool, initdeferred: bool) {
        self.deferrable = deferrable;
        self.initdeferred = initdeferred;
    }

    /// `confupdtype`, `confdeltype` and `confmatchtype`.
    pub(crate) fn catalog_codes(&self) -> (char, char, char) {
        let code = |s: &str| s.chars().next().unwrap_or(' ');
        (
            code(&self.upd_action),
            code(&self.del_action),
            code(&self.match_type),
        )
    }

    /// `confmatchtype = 'f'`: `MATCH FULL`.
    pub(crate) fn match_full(&self) -> bool {
        self.match_type == "f"
    }

    fn of(c: &typedpg_pg_query::ast::Constraint) -> Self {
        let or = |s: &str, default: &str| {
            if s.is_empty() {
                default.to_owned()
            } else {
                s.to_owned()
            }
        };
        FkDetails {
            upd_action: or(&c.fk_upd_action, "a"),
            del_action: or(&c.fk_del_action, "a"),
            match_type: or(&c.fk_matchtype, "s"),
            deferrable: c.deferrable,
            initdeferred: c.initdeferred,
            parent: None,
            index: None,
        }
    }

    /// The same definition, the parent link aside.
    fn same_as(&self, other: &FkDetails) -> bool {
        self.upd_action == other.upd_action
            && self.del_action == other.del_action
            && self.match_type == other.match_type
            && self.deferrable == other.deferrable
            && self.initdeferred == other.initdeferred
    }
}

/// The foreign keys cloned from `con` into partitions (`conparentid`).
pub(crate) fn fk_clones(interp: &PgCatalog, con: PgConstraintOid) -> Vec<PgConstraintOid> {
    let mut clones: Vec<PgConstraintOid> = interp
        .fk_details
        .iter()
        .filter(|(_, d)| d.parent == Some(con))
        .map(|(oid, _)| *oid)
        .filter(|oid| interp.pg_constraint.contains_key(oid))
        .collect();
    clones.sort();
    clones
}

/// The constraint `con` was cloned from, if any.
pub(crate) fn fk_parent(interp: &PgCatalog, con: PgConstraintOid) -> Option<PgConstraint> {
    let parent = interp.fk_details.get(&con)?.parent?;
    interp.pg_constraint.get(&parent).cloned()
}

/// The topmost constraint `con` derives from (following `conparentid`),
/// if it derives from any.
pub(crate) fn fk_root(interp: &PgCatalog, con: PgConstraintOid) -> Option<PgConstraint> {
    let mut root = fk_parent(interp, con)?;
    while let Some(parent) = fk_parent(interp, root.oid) {
        root = parent;
    }
    Some(root)
}

/// addFkRecurseReferencing: a foreign key of a partitioned table reaches
/// every partition — attached to an equivalent foreign key the partition
/// has, or cloned. `base` is the name clones are named after: ADD FOREIGN
/// KEY's own, at every level (its Constraint node is passed down); `None`
/// for CloneFkReferencing's, which names each level after the clone above
/// it.
fn recurse_referencing(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    con: PgConstraintOid,
    base: Option<&str>,
) -> Result<(), DdlError> {
    if interp.pg_class.get(&relid).map(|c| c.relkind) != Some(RelKind::Partitioned) {
        return Ok(());
    }
    for part in super::inherit::children_of(interp, relid) {
        attach_or_clone(interp, part, con, base)?;
    }
    Ok(())
}

/// tryAttachPartitionForeignKey / CloneFkReferencing for one partition
/// (`base`: see [`recurse_referencing`]).
fn attach_or_clone(
    interp: &mut PgCatalog,
    part: PgClassOid,
    parent_con: PgConstraintOid,
    base: Option<&str>,
) -> Result<(), DdlError> {
    let Some(parent) = interp.pg_constraint.get(&parent_con).cloned() else {
        return Ok(());
    };
    // addFkRecurseReferencing / CloneFkReferencing: a foreign partition
    // can't have the key.
    if interp.pg_class.get(&part).map(|c| c.relkind) == Some(RelKind::ForeignTable) {
        return Err(DdlError::UnsupportedDdl(
            "foreign key constraints are not supported on foreign tables".into(),
        ));
    }
    let parent_details = interp.fk_details.get(&parent_con).cloned();
    // The key columns, by name in the partition.
    let parent_attrs = interp.attributes_of(parent.conrelid).to_vec();
    let names: Vec<String> = parent
        .conkey
        .iter()
        .filter_map(|an| {
            parent_attrs
                .iter()
                .find(|a| a.attnum == *an)
                .map(|a| a.attname.clone())
        })
        .collect();
    let mapped: Vec<i16> = names
        .iter()
        .filter_map(|n| interp.attribute_by_name(part, n).map(|a| a.attnum))
        .collect();
    let part_name = relname_of(interp, part);
    let mut candidates: Vec<PgConstraint> = interp
        .pg_constraint
        .values()
        .filter(|c| {
            c.conrelid == part
                && c.contype == ConType::ForeignKey
                && c.confrelid == parent.confrelid
                && c.conkey == mapped
                && c.confkey == parent.confkey
        })
        .cloned()
        .collect();
    // tryAttachPartitionForeignKey takes the partition's keys from its
    // foreign-key list: by name (the relcache list's index order).
    candidates.sort_by(|a, b| {
        a.conname
            .as_bytes()
            .cmp(b.conname.as_bytes())
            .then(a.oid.cmp(&b.oid))
    });
    for candidate in candidates {
        if candidate.conenforced != parent.conenforced {
            return Err(DdlError::Parse(format!(
                "constraint \"{}\" enforceability conflicts with constraint \"{}\" on relation \
                 \"{part_name}\"",
                parent.conname, candidate.conname
            )));
        }
        let details = interp.fk_details.get(&candidate.oid).cloned();
        let attachable = details.as_ref().is_none_or(|d| d.parent.is_none())
            && match (&details, &parent_details) {
                (Some(d), Some(p)) => d.same_as(p),
                _ => true,
            };
        if !attachable {
            continue;
        }
        // AttachPartitionForeignKey: the key's own rows for the
        // partitions of the table it references go (the parent's now
        // stand for them); its partitions' clones stay.
        drop_derived_rows_on(interp, candidate.oid, part);
        // tryAttachPartitionForeignKey: a NOT VALID key adopted by a valid
        // one is validated (its rows are checked).
        let validate = parent.convalidated && !candidate.convalidated;
        if let Some(row) = interp.pg_constraint.get_mut(&candidate.oid) {
            row.conislocal = false;
            row.coninhcount = 1;
            if validate {
                row.convalidated = true;
            }
        }
        if validate {
            for_each_fk_clone(interp, candidate.oid, &|c| c.convalidated = true);
        }
        let mut details = details.or(parent_details.clone()).unwrap_or(FkDetails {
            upd_action: "a".into(),
            del_action: "a".into(),
            match_type: "s".into(),
            deferrable: false,
            initdeferred: false,
            parent: None,
            index: None,
        });
        details.parent = Some(parent_con);
        interp.fk_details.insert(candidate.oid, details);
        return Ok(());
    }
    // No luck finding a good constraint to reuse; create our own
    // (addFkConstraint), under the parent's name unless the partition uses
    // it — then `name_1`, `name_2`, … the first no constraint in the schema
    // has.
    let name = derived_fk_name(interp, part, base.unwrap_or(&parent.conname));
    let oid = PgConstraintOid::from_nonzero(interp.alloc_oid()?);
    interp.insert_pg_constraint(PgConstraint {
        oid,
        conname: name,
        conrelid: part,
        contype: ConType::ForeignKey,
        conkey: mapped,
        confrelid: parent.confrelid,
        confkey: parent.confkey.clone(),
        conislocal: false,
        coninhcount: 1,
        conenforced: parent.conenforced,
        convalidated: parent.convalidated,
        connoinherit: false,
        conperiod: parent.conperiod,
    });
    if let Some(mut details) = parent_details {
        details.parent = Some(parent_con);
        interp.fk_details.insert(oid, details);
    }
    recurse_referencing(interp, part, oid, base)
}

/// CloneForeignKeyConstraints (CREATE TABLE ... PARTITION OF, ATTACH
/// PARTITION): the new partition gets the partitioned table's foreign keys
/// — it can't be the table one of them references.
pub(super) fn clone_parent_fks(
    interp: &mut PgCatalog,
    parent: PgClassOid,
    part: PgClassOid,
) -> Result<(), DdlError> {
    let mut fks: Vec<PgConstraint> = interp
        .pg_constraint
        .values()
        .filter(|c| c.conrelid == parent && c.contype == ConType::ForeignKey)
        .cloned()
        .collect();
    // ATExecAttachPartition and CloneFkReferencing walk the table's
    // foreign-key list (relcache): by name, the order of the pg_constraint
    // index on (conrelid, contypid, conname).
    fks.sort_by(|a, b| {
        a.conname
            .as_bytes()
            .cmp(b.conname.as_bytes())
            .then(a.oid.cmp(&b.oid))
    });
    let oids: Vec<PgConstraintOid> = fks.iter().map(|c| c.oid).collect();
    if let Some(fk) = fks.iter().find(|fk| fk.confrelid == Some(part)) {
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot attach table \"{}\" as a partition because it is referenced by foreign key \
             \"{}\"",
            relname_of(interp, part),
            fk.conname
        )));
    }
    // Cloning a key that references one of the partition's own partitions
    // (CloneFkReferencing → CheckTableNotInUse) finds that one already open
    // as the referenced table.
    let below = super::inherit::all_inheritors(interp, part);
    if let Some(target) = fks
        .iter()
        .filter_map(|fk| fk.confrelid)
        .find(|r| *r != part && below.contains(r))
    {
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot ALTER TABLE \"{}\" because it is being used by active queries in this \
             session",
            relname_of(interp, target)
        )));
    }
    // CloneFkReferencing: not a constraint whose parent is cloned too (the
    // rows derived for referenced partitions).
    for fk in fks {
        let parent_cloned = interp
            .fk_details
            .get(&fk.oid)
            .and_then(|d| d.parent)
            .is_some_and(|p| oids.contains(&p));
        if !parent_cloned {
            attach_or_clone(interp, part, fk.oid, None)?;
        }
    }
    clone_referenced_fks(interp, parent, part)
}

/// DetachPartitionFinalize, once `part` has left `parent`: the
/// partition's inherited foreign keys become its own (with rows for the
/// partitions of a partitioned table they reference), and the rows derived
/// for it as a referenced partition go (with those derived from them).
pub(super) fn detach_fks(
    interp: &mut PgCatalog,
    parent: PgClassOid,
    part: PgClassOid,
) -> Result<(), DdlError> {
    // The partition's keys inherited from the parent's become its own.
    let inherited: Vec<PgConstraintOid> = interp
        .pg_constraint
        .values()
        .filter(|c| c.conrelid == part && c.contype == ConType::ForeignKey)
        .filter(|c| fk_parent(interp, c.oid).is_some_and(|p| p.conrelid == parent))
        .map(|c| c.oid)
        .collect();
    for oid in &inherited {
        if let Some(row) = interp.pg_constraint.get_mut(oid) {
            row.conislocal = true;
            row.coninhcount = 0;
        }
        if let Some(d) = interp.fk_details.get_mut(oid) {
            d.parent = None;
        }
    }
    // A key now standalone that references a partitioned table gets its
    // own rows for the referenced partitions (addFkRecurseReferenced) — the
    // parent's stay with the parent; its own partitions' keys still derive
    // from it, and need none. A self-reference of the parent included:
    // the partition has left, so the rows are for the others.
    for oid in inherited {
        let Some(name) = interp.pg_constraint.get(&oid).map(|c| c.conname.clone()) else {
            continue;
        };
        recurse_referenced(interp, oid, &name)?;
    }
    // Then every derived row referencing the partition goes, whatever its
    // parent references (DetachPartitionFinalize drops each row with
    // `confrelid` the partition and a `conparentid`), with those derived
    // from it — after the new rows are named: their names stay taken
    // until then.
    let referenced: Vec<PgConstraintOid> = interp
        .pg_constraint
        .values()
        .filter(|c| c.contype == ConType::ForeignKey && c.confrelid == Some(part))
        .filter(|c| fk_parent(interp, c.oid).is_some())
        .map(|c| c.oid)
        .collect();
    for oid in referenced {
        drop_fk_clones(interp, oid);
        interp.pg_constraint.remove(&oid);
        interp.fk_details.remove(&oid);
    }
    Ok(())
}

/// A partitioned table's foreign key goes with the clones in its
/// partitions (their DEPENDENCY_INTERNAL on it).
/// The foreign keys that go with unique index `index` of `relid` over
/// columns `key` (PG's FK depends on its referenced index): those
/// referencing exactly `key` — unless another unique index or constraint
/// of `relid` (non-partial, no expressions) covers the same columns.
pub(crate) fn fks_relying_on(
    interp: &PgCatalog,
    relid: PgClassOid,
    key: &std::collections::BTreeSet<i16>,
    index: PgClassOid,
) -> Vec<PgConstraintOid> {
    // A key whose referenced index is recorded relies on that one alone.
    let recorded = |c: &PgConstraint| {
        interp
            .fk_details
            .get(&c.oid)
            .and_then(|d| d.index)
            .filter(|i| interp.pg_index.contains_key(i))
    };
    let top_level = |c: &PgConstraint| {
        c.contype == ConType::ForeignKey
            && c.confrelid == Some(relid)
            && interp
                .fk_details
                .get(&c.oid)
                .is_none_or(|d| d.parent.is_none())
    };
    let mut fks: Vec<PgConstraintOid> = interp
        .pg_constraint
        .values()
        .filter(|c| top_level(c) && recorded(c) == Some(index))
        .map(|c| c.oid)
        .collect();
    // The others (no index recorded): by their columns, when no other
    // unique index covers them.
    let covers = |i: &crate::pg_catalog::PgIndex| {
        i.indrelid == relid
            && i.indisunique
            && i.indpred.is_none()
            && i.indexprs.is_empty()
            && i.indkey[..(i.indnkeyatts.max(0) as usize).min(i.indkey.len())]
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                == *key
    };
    if !interp
        .pg_index
        .values()
        .any(|i| i.indexrelid != index && covers(i))
    {
        fks.extend(
            interp
                .pg_constraint
                .values()
                .filter(|c| {
                    top_level(c)
                        && recorded(c).is_none()
                        && c.confkey
                            .iter()
                            .copied()
                            .collect::<std::collections::BTreeSet<_>>()
                            == *key
                })
                .map(|c| c.oid),
        );
    }
    fks.sort();
    fks
}

/// Drop foreign key `con` (and its clones), as a CASCADE through what it
/// depends on does; views over its tables have their nullability derived
/// again.
pub(crate) fn drop_fk_cascaded(interp: &mut PgCatalog, con: PgConstraintOid) {
    let Some(row) = interp.pg_constraint.remove(&con) else {
        return;
    };
    interp.fk_details.remove(&con);
    drop_fk_clones(interp, con);
    crate::ddl::views::refresh_dependent_view_nullability(interp, row.conrelid, true);
}

pub(crate) fn drop_fk_clones(interp: &mut PgCatalog, con: PgConstraintOid) {
    for clone in fk_clones(interp, con) {
        drop_fk_clones(interp, clone);
        interp.pg_constraint.remove(&clone);
        interp.fk_details.remove(&clone);
    }
}

/// Drop the rows deriving from `con` (recursively) that are on relation
/// `rel` itself: a key's rows for the referenced table's partitions.
fn drop_derived_rows_on(interp: &mut PgCatalog, con: PgConstraintOid, rel: PgClassOid) {
    for clone in fk_clones(interp, con) {
        if interp.pg_constraint.get(&clone).map(|c| c.conrelid) == Some(rel) {
            drop_fk_clones(interp, clone);
            interp.pg_constraint.remove(&clone);
            interp.fk_details.remove(&clone);
        }
    }
}

/// Apply `f` to the clones of `con`, recursively.
pub(super) fn for_each_fk_clone(
    interp: &mut PgCatalog,
    con: PgConstraintOid,
    f: &dyn Fn(&mut PgConstraint),
) {
    for clone in fk_clones(interp, con) {
        if let Some(row) = interp.pg_constraint.get_mut(&clone) {
            f(row);
        }
        for_each_fk_clone(interp, clone, f);
    }
}
