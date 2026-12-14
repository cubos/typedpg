use super::*;
use typedpg_pg_query::NodeBox;
use typedpg_pg_query::ast;

/// Emit `pg_constraint` rows for every PRIMARY KEY / UNIQUE / CHECK /
/// FOREIGN KEY constraint declared on a freshly-built table. FK targets
/// are validated (existence, column existence, type compatibility, and
/// uniqueness coverage on the referenced columns) and recorded with
/// `confrelid`/`confkey` so the dependency graph is traversable.
///
/// DefineRelation's order: the CHECK constraints, then the not-null ones
/// (`record_not_nulls`), then the index-backed ones. The foreign keys are
/// returned, for [`add_pending_foreign_keys`] once the rest of the
/// statement — LIKE clauses included — has run.
pub(crate) fn emit_constraints(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    relname: &str,
    stmt: &CreateStmt,
    record_not_nulls: &dyn Fn(&mut PgCatalog) -> Result<(), DdlError>,
) -> Result<Vec<PendingFk>, DdlError> {
    let attinfo_by_name: std::collections::HashMap<String, (i16, PgTypeOid)> = interp
        .attributes_of(relid)
        .iter()
        .map(|a| (a.attname.clone(), (a.attnum, a.atttypid)))
        .collect();
    let attnum_of = |name: &str| attinfo_by_name.get(name).map(|(an, _)| *an);

    let mut to_emit: Vec<PendingConstraint> = Vec::new();
    // The parse node of each `to_emit` entry, for DefineIndex's checks of
    // the index-backed ones.
    let mut specs: Vec<&typedpg_pg_query::ast::Constraint> = Vec::new();
    let mut pending_fks: Vec<PendingFk> = Vec::new();

    // Column-level constraints.
    let mut column_constraints: Vec<(&typedpg_pg_query::ast::ColumnDef, Vec<_>)> = Vec::new();
    for elt in &stmt.table_elts {
        if let Some(ast::Node::ColumnDef(cd)) = elt.as_ref() {
            column_constraints.push((&**cd, fold_constraint_attrs(&cd.constraints)?));
        }
    }
    for (cd, constraints) in &column_constraints {
        let Some(an) = attnum_of(&cd.colname) else {
            continue;
        };
        for c in constraints {
            match c.contype {
                ConstrType::ConstrPrimary => {
                    to_emit.push((
                        ConName::from_explicit(
                            &c.conname,
                            ConName::Relation {
                                addition: String::new(),
                                label: "pkey",
                            },
                        ),
                        ConType::PrimaryKey,
                        vec![an],
                        None,
                        Vec::new(),
                        None,
                        c.deferrable,
                        include_attnums(interp, relid, c)?.0,
                        false,
                    ));
                    specs.push(c);
                }
                ConstrType::ConstrUnique => {
                    to_emit.push((
                        ConName::from_explicit(
                            &c.conname,
                            ConName::Relation {
                                addition: cd.colname.clone(),
                                label: "key",
                            },
                        ),
                        ConType::Unique,
                        vec![an],
                        None,
                        Vec::new(),
                        None,
                        c.deferrable,
                        include_attnums(interp, relid, c)?.0,
                        false,
                    ));
                    specs.push(c);
                }
                ConstrType::ConstrCheck => {
                    to_emit.push((
                        ConName::from_explicit(
                            &c.conname,
                            ConName::Constraint {
                                addition: check_name_addition(interp, relid, c.raw_expr.as_ref()),
                                label: "check",
                            },
                        ),
                        ConType::Check,
                        check_conkey(interp, relid, c.raw_expr.as_ref()),
                        None,
                        Vec::new(),
                        Some((
                            check_inherit::CheckDef::new(
                                check_inherit::StoredExpr::written(c.raw_expr.as_ref()),
                                c.is_no_inherit,
                            ),
                            c.is_enforced,
                        )),
                        c.deferrable,
                        include_attnums(interp, relid, c)?.0,
                        false,
                    ));
                    specs.push(c);
                }
                ConstrType::ConstrForeign => {
                    pending_fks.push((
                        (*c).clone(),
                        vec![cd.colname.clone()],
                        ConName::Constraint {
                            addition: cd.colname.clone(),
                            label: "fkey",
                        },
                    ));
                }
                _ => {}
            }
        }
    }

    // Table-level constraints.
    for elt in stmt.constraints.iter().chain(stmt.table_elts.iter()) {
        let Some(ast::Node::Constraint(c)) = elt.as_ref() else {
            continue;
        };
        let column_names: Vec<String> = c
            .keys
            .iter()
            .filter_map(|k| match k.as_ref()? {
                ast::Node::String(s) => Some(s.sval.clone()),
                _ => None,
            })
            .collect();
        let columns: Vec<i16> = column_names.iter().filter_map(|n| attnum_of(n)).collect();
        match c.contype {
            ConstrType::ConstrPrimary if !columns.is_empty() => {
                check_key_column_list(interp, relid, c, &column_names)?;
                to_emit.push((
                    ConName::from_explicit(
                        &c.conname,
                        ConName::Relation {
                            addition: String::new(),
                            label: "pkey",
                        },
                    ),
                    ConType::PrimaryKey,
                    columns,
                    None,
                    Vec::new(),
                    None,
                    c.deferrable,
                    include_attnums(interp, relid, c)?.0,
                    c.without_overlaps,
                ));
                specs.push(c);
            }
            ConstrType::ConstrUnique if !columns.is_empty() => {
                check_key_column_list(interp, relid, c, &column_names)?;
                to_emit.push((
                    ConName::from_explicit(
                        &c.conname,
                        ConName::Relation {
                            addition: crate::ddl::util::index_name_addition(
                                &[
                                    column_names.as_slice(),
                                    &include_attnums(interp, relid, c)?.1,
                                ]
                                .concat(),
                            ),
                            label: "key",
                        },
                    ),
                    ConType::Unique,
                    columns,
                    None,
                    Vec::new(),
                    None,
                    c.deferrable,
                    include_attnums(interp, relid, c)?.0,
                    c.without_overlaps,
                ));
                specs.push(c);
            }
            ConstrType::ConstrCheck => {
                to_emit.push((
                    ConName::from_explicit(
                        &c.conname,
                        ConName::Constraint {
                            addition: check_name_addition(interp, relid, c.raw_expr.as_ref()),
                            label: "check",
                        },
                    ),
                    ConType::Check,
                    check_conkey(interp, relid, c.raw_expr.as_ref()),
                    None,
                    Vec::new(),
                    Some((
                        check_inherit::CheckDef::new(
                            check_inherit::StoredExpr::written(c.raw_expr.as_ref()),
                            c.is_no_inherit,
                        ),
                        c.is_enforced,
                    )),
                    c.deferrable,
                    include_attnums(interp, relid, c)?.0,
                    false,
                ));
                specs.push(c);
            }
            ConstrType::ConstrExclusion => {
                let (keys, names) = exclusion_keys(interp, relid, c)?;
                to_emit.push((
                    ConName::from_explicit(
                        &c.conname,
                        ConName::Relation {
                            addition: crate::ddl::util::index_name_addition(
                                &[names.as_slice(), &include_attnums(interp, relid, c)?.1].concat(),
                            ),
                            label: "excl",
                        },
                    ),
                    ConType::Exclusion,
                    keys,
                    None,
                    Vec::new(),
                    None,
                    c.deferrable,
                    include_attnums(interp, relid, c)?.0,
                    false,
                ));
                specs.push(c);
            }
            ConstrType::ConstrForeign => {
                // Table-level FK uses `fk_attrs` for the local columns;
                // `keys` only carries column lists on PK / UNIQUE.
                let fk_names: Vec<String> = c
                    .fk_attrs
                    .iter()
                    .filter_map(|k| match k.as_ref()? {
                        ast::Node::String(s) => Some(s.sval.clone()),
                        _ => None,
                    })
                    .collect();
                let default_name = ConName::Constraint {
                    addition: crate::ddl::util::index_name_addition(&fk_names),
                    label: "fkey",
                };
                pending_fks.push(((**c).clone(), fk_names, default_name));
            }
            _ => {}
        }
    }

    // transformIndexConstraints drops a PRIMARY KEY / UNIQUE spec that
    // repeats an earlier one's key (an unnamed duplicate; a PRIMARY KEY wins
    // over a UNIQUE).
    let mut kept: Vec<(PendingConstraint, &typedpg_pg_query::ast::Constraint)> = Vec::new();
    for (pending, spec) in to_emit.into_iter().zip(specs) {
        let index_backed = |t: ConType| matches!(t, ConType::PrimaryKey | ConType::Unique);
        let dup = kept.iter().position(|(k, _)| {
            index_backed(k.1)
                && index_backed(pending.1)
                && k.2 == pending.2
                && k.7 == pending.7
                && k.8 == pending.8
        });
        match dup {
            Some(i) if !pending.0.is_explicit() || !kept[i].0.0.is_explicit() => {
                if pending.1 == ConType::PrimaryKey && kept[i].0.1 == ConType::Unique {
                    kept[i] = (pending, spec);
                }
            }
            _ => kept.push((pending, spec)),
        }
    }
    let (checks, indexed): (Vec<_>, Vec<_>) =
        kept.into_iter().partition(|(k, _)| k.1 == ConType::Check);
    let mut kept = checks;
    let n_checks = kept.len();
    kept.extend(indexed);
    let n_all = kept.len();
    let mut check_names: Vec<String> = Vec::new();
    for (
        i,
        ((conname, contype, conkey, confrelid, confkey, check, deferrable, include, period), spec),
    ) in kept.into_iter().enumerate()
    {
        if i == n_checks {
            record_not_nulls(interp)?;
        }
        let conname = conname.resolve(interp, relid);
        // AddRelationNewConstraints: two CHECK constraints of one command
        // can't share a name.
        if contype == ConType::Check {
            if check_names.contains(&conname) {
                return Err(DdlError::DuplicateObject(format!(
                    "check constraint \"{conname}\" already exists"
                )));
            }
            check_names.push(conname.clone());
            if let Some((def, _)) = check.as_ref() {
                check_inherit::check_no_inherit_allowed(interp, relid, def.no_inherit)?;
            }
        }
        let oid = emit_constraint_with_backing_index(
            interp,
            relid,
            conname,
            contype,
            conkey,
            confrelid,
            confkey,
            deferrable,
            include,
            period,
            false,
            Some(spec),
        )?;
        if let Some((mut def, enforced)) = check {
            def.cook(interp, relid);
            // CREATE TABLE's constraints are valid unless NOT ENFORCED.
            if let Some(row) = interp.pg_constraint.get_mut(&oid) {
                row.connoinherit = def.no_inherit;
                row.conenforced = enforced;
                row.convalidated = enforced;
            }
            interp.check_defs.insert(oid, def);
            crate::ddl::depend::record_check_constraint(interp, oid);
        }
    }
    if n_all == n_checks {
        record_not_nulls(interp)?;
    }
    let _ = relname;
    Ok(pending_fks)
}

/// A FOREIGN KEY of a CREATE TABLE: `(constraint, local columns, default
/// name)`.
pub(crate) type PendingFk = (typedpg_pg_query::ast::Constraint, Vec<String>, ConName);

/// Add a CREATE TABLE's FOREIGN KEYs. They come last, after this table's
/// own PRIMARY KEY / UNIQUE constraints and its LIKE clauses' indexes, so
/// a self-reference finds them: transformCreateStmt queues the LIKE
/// clauses ahead of the foreign keys, which transformFKConstraints turns
/// into ALTER TABLE ADD CONSTRAINT.
pub(crate) fn add_pending_foreign_keys(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    pending_fks: Vec<PendingFk>,
) -> Result<(), DdlError> {
    for (c, local_names, default_name) in pending_fks {
        super::foreign_keys::add_foreign_key(
            interp,
            relid,
            &c,
            &local_names,
            default_name,
            true,
            true,
        )?;
    }
    Ok(())
}

/// transformIndexConstraint's checks of a PRIMARY KEY / UNIQUE column
/// list: no column twice, and for WITHOUT OVERLAPS at least two columns,
/// the last a range or multirange (or a domain over one). A column that
/// doesn't exist is left to DefineIndex.
fn check_key_column_list(
    interp: &PgCatalog,
    relid: PgClassOid,
    c: &typedpg_pg_query::ast::Constraint,
    names: &[String],
) -> Result<(), DdlError> {
    let what = if c.contype == ConstrType::ConstrPrimary {
        "primary key constraint"
    } else {
        "unique constraint"
    };
    for (i, name) in names.iter().enumerate() {
        if names[..i].contains(name) {
            return Err(DdlError::DuplicateObject(format!(
                "column \"{name}\" appears twice in {what}"
            )));
        }
        if c.without_overlaps
            && i == names.len() - 1
            && let Some(attr) = interp.attribute_by_name(relid, name)
        {
            let base = interp.unwrap_domain(attr.atttypid);
            let range_like = interp
                .pg_type
                .get(&base)
                .is_some_and(|t| matches!(t.typtype, TypType::Range | TypType::Multirange));
            if !range_like {
                return Err(DdlError::Parse(format!(
                    "column \"{name}\" in WITHOUT OVERLAPS is not a range or multirange type"
                )));
            }
        }
    }
    if c.without_overlaps && names.len() < 2 {
        return Err(DdlError::Parse(
            "constraint using WITHOUT OVERLAPS needs at least two columns".into(),
        ));
    }
    Ok(())
}

/// DefineIndex for a WITHOUT OVERLAPS key's GiST index: every key column
/// needs a default GiST operator class (a scalar one only has it through
/// btree_gist), and a partition key column can't be the WITHOUT OVERLAPS
/// one — its operator is `&&`, not the partitioning equality.
fn check_without_overlaps_index(
    interp: &PgCatalog,
    relid: PgClassOid,
    attnums: &[i16],
) -> Result<(), DdlError> {
    let attrs = interp.attributes_of(relid);
    for attnum in attnums {
        if let Some(attr) = attrs.iter().find(|a| a.attnum == *attnum) {
            crate::ddl::opclass::resolve_index_opclass(interp, &[], attr.atttypid, "gist")?;
        }
    }
    if let (Some(part_key), Some(period)) = (interp.partition_keys.get(&relid), attnums.last())
        && part_key.contains(period)
    {
        let name = attrs
            .iter()
            .find(|a| a.attnum == *period)
            .map(|a| a.attname.clone())
            .unwrap_or_default();
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot match partition key to index on column \"{name}\" using non-equal operator \
             \"&&\""
        )));
    }
    Ok(())
}

/// The INCLUDE columns of an index-backed constraint, as attnums and names
/// (transformIndexConstraint: each must exist).
fn include_attnums(
    interp: &PgCatalog,
    relid: PgClassOid,
    c: &typedpg_pg_query::ast::Constraint,
) -> Result<(Vec<i16>, Vec<String>), DdlError> {
    let mut attnums = Vec::new();
    let mut names = Vec::new();
    for name in c
        .including
        .iter()
        .filter_map(|n| crate::ddl::util::node_string(n.as_ref()))
    {
        let attnum = interp
            .attribute_by_name(relid, name)
            .map(|a| a.attnum)
            .ok_or_else(|| {
                DdlError::Parse(format!("column \"{name}\" named in key does not exist"))
            })?;
        attnums.push(attnum);
        names.push(name.to_owned());
    }
    Ok((attnums, names))
}

/// transformConstraintAttrs (parse_utilcmd.c): a column's `[NOT]
/// DEFERRABLE` / `INITIALLY {DEFERRED | IMMEDIATE}` / `[NOT] ENFORCED`
/// clauses arrive as separate attribute nodes that apply to the constraint
/// before them; a lone INITIALLY DEFERRED implies DEFERRABLE, and a NOT
/// ENFORCED constraint is also NOT VALID. Deferrability only suits a key or
/// foreign-key constraint, enforceability a CHECK or foreign key.
pub(crate) fn fold_constraint_attrs(
    constraints: &[Option<typedpg_pg_query::ast::Node>],
) -> Result<Vec<typedpg_pg_query::ast::Constraint>, DdlError> {
    use ConstrType as C;
    let mut out: Vec<typedpg_pg_query::ast::Constraint> = Vec::new();
    let mut saw_deferrability = false;
    let mut saw_initially = false;
    let mut saw_enforced = false;
    let syntax = |msg: &str| DdlError::Parse(msg.to_owned());
    for n in constraints {
        let Some(ast::Node::Constraint(c)) = n.as_ref() else {
            continue;
        };
        let attr = c.contype;
        let is_attr = matches!(
            attr,
            C::ConstrAttrDeferrable
                | C::ConstrAttrNotDeferrable
                | C::ConstrAttrDeferred
                | C::ConstrAttrImmediate
                | C::ConstrAttrEnforced
                | C::ConstrAttrNotEnforced
        );
        if !is_attr {
            saw_deferrability = false;
            saw_initially = false;
            saw_enforced = false;
            out.push((**c).clone());
            continue;
        }
        let last = out.last_mut();
        let last_type = last.as_ref().map(|l| l.contype);
        // SUPPORTS_ATTRS.
        let supports_deferrability = matches!(
            last_type,
            Some(C::ConstrPrimary | C::ConstrUnique | C::ConstrExclusion | C::ConstrForeign)
        );
        let supports_enforced = matches!(last_type, Some(C::ConstrCheck | C::ConstrForeign));
        match attr {
            C::ConstrAttrDeferrable | C::ConstrAttrNotDeferrable => {
                let deferrable = attr == C::ConstrAttrDeferrable;
                if !supports_deferrability {
                    return Err(syntax(if deferrable {
                        "misplaced DEFERRABLE clause"
                    } else {
                        "misplaced NOT DEFERRABLE clause"
                    }));
                }
                if saw_deferrability {
                    return Err(syntax(
                        "multiple DEFERRABLE/NOT DEFERRABLE clauses not allowed",
                    ));
                }
                saw_deferrability = true;
                let last = last.expect("supports_deferrability implies a constraint");
                last.deferrable = deferrable;
                if !deferrable && saw_initially && last.initdeferred {
                    return Err(syntax(
                        "constraint declared INITIALLY DEFERRED must be DEFERRABLE",
                    ));
                }
            }
            C::ConstrAttrDeferred | C::ConstrAttrImmediate => {
                let deferred = attr == C::ConstrAttrDeferred;
                if !supports_deferrability {
                    return Err(syntax(if deferred {
                        "misplaced INITIALLY DEFERRED clause"
                    } else {
                        "misplaced INITIALLY IMMEDIATE clause"
                    }));
                }
                if saw_initially {
                    return Err(syntax(
                        "multiple INITIALLY IMMEDIATE/DEFERRED clauses not allowed",
                    ));
                }
                saw_initially = true;
                let last = last.expect("supports_deferrability implies a constraint");
                last.initdeferred = deferred;
                if deferred {
                    if !saw_deferrability {
                        last.deferrable = true;
                    } else if !last.deferrable {
                        return Err(syntax(
                            "constraint declared INITIALLY DEFERRED must be DEFERRABLE",
                        ));
                    }
                }
            }
            _ => {
                let enforced = attr == C::ConstrAttrEnforced;
                if !supports_enforced {
                    return Err(syntax(if enforced {
                        "misplaced ENFORCED clause"
                    } else {
                        "misplaced NOT ENFORCED clause"
                    }));
                }
                if saw_enforced {
                    return Err(syntax("multiple ENFORCED/NOT ENFORCED clauses not allowed"));
                }
                saw_enforced = true;
                let last = last.expect("supports_enforced implies a constraint");
                last.is_enforced = enforced;
                if !enforced {
                    // A NOT ENFORCED constraint must be marked as invalid.
                    last.skip_validation = true;
                    last.initially_valid = false;
                }
            }
        }
    }
    Ok(out)
}

/// Insert a `pg_constraint` row and, for PK/UNIQUE, the backing
/// `pg_class` (relkind = 'i') + `pg_index` rows that PG auto-creates.
///
/// PG conflates the constraint and its backing index — `<table>_pkey` is
/// both a constraint and an index, sharing one name. Mirror that so DROP
/// COLUMN / DROP TABLE cascade through `pg_index` and `ON CONFLICT ON
/// CONSTRAINT name` finds the index by its conname.
///
/// `spec` is the constraint as written, whose index DefineIndex checks
/// ([`crate::ddl::indexes::define_constraint_index`]); `None` for a copy of
/// an existing constraint (LIKE), whose caller records the index's keys.
#[allow(clippy::too_many_arguments)] // one field per pg_constraint column
pub(super) fn emit_constraint_with_backing_index(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    conname: String,
    contype: ConType,
    conkey: Vec<i16>,
    confrelid: Option<PgClassOid>,
    confkey: Vec<i16>,
    deferrable: bool,
    include: Vec<i16>,
    period: bool,
    index_only: bool,
    spec: Option<&typedpg_pg_query::ast::Constraint>,
) -> Result<PgConstraintOid, DdlError> {
    let index_backed = matches!(
        contype,
        ConType::PrimaryKey | ConType::Unique | ConType::Exclusion
    );
    let index_def = match spec {
        Some(c) if index_backed => Some(crate::ddl::indexes::define_constraint_index(
            interp, relid, c, &conkey, &include, period,
        )?),
        _ => None,
    };
    if period && contype != ConType::ForeignKey {
        check_without_overlaps_index(interp, relid, &conkey)?;
    }
    if contype == ConType::PrimaryKey {
        check_no_primary_key(interp, relid)?;
    }
    if matches!(contype, ConType::PrimaryKey | ConType::Unique) {
        let label = if contype == ConType::PrimaryKey {
            "PRIMARY KEY"
        } else {
            "UNIQUE"
        };
        let collations: Vec<_> = conkey
            .iter()
            .map(|&a| {
                interp
                    .attributes_of(relid)
                    .iter()
                    .find(|att| att.attnum == a)
                    .and_then(|att| att.attcollation)
            })
            .collect();
        let classes = index_def
            .as_ref()
            .map(|d| d.indclass.clone())
            .unwrap_or_default();
        check_unique_covers_partition_key(interp, relid, &conkey, &collations, &classes, label)?;
    }
    if matches!(
        contype,
        ConType::PrimaryKey | ConType::Unique | ConType::Exclusion
    ) {
        use crate::ddl::indexes::{IndexUse, check_index_columns};
        let usage = if contype == ConType::PrimaryKey {
            IndexUse::Primary
        } else {
            IndexUse::Constraint
        };
        let columns: Vec<i16> = conkey.iter().chain(&include).copied().collect();
        check_index_columns(interp, relid, &columns, &[], usage)?;
    }
    if matches!(
        contype,
        ConType::PrimaryKey | ConType::Unique | ConType::Exclusion
    ) {
        // index_create: the index is a relation of the schema, and the
        // constraint's name must be free on the table.
        let nsoid = interp.pg_class.get(&relid).map(|c| c.relnamespace);
        if let Some(ns) = nsoid
            && interp.class_by_qname.contains_key(&(ns, conname.clone()))
        {
            return Err(DdlError::DuplicateObject(format!(
                "relation \"{conname}\" already exists"
            )));
        }
        if interp
            .pg_constraint
            .values()
            .any(|c| c.conrelid == relid && c.conname == conname)
        {
            return Err(DdlError::DuplicateObject(format!(
                "constraint \"{conname}\" for relation \"{}\" already exists",
                relname_of(interp, relid)
            )));
        }
    }
    let oid = PgConstraintOid::from_nonzero(interp.alloc_oid()?);
    interp.insert_pg_constraint(PgConstraint {
        oid,
        conname: conname.clone(),
        conrelid: relid,
        contype,
        conkey: conkey.clone(),
        confrelid,
        confkey,
        conislocal: true,
        coninhcount: 0,
        conenforced: true,
        convalidated: true,
        // index_constraint_create: a local index constraint is NO INHERIT
        // (only a partition's, inherited from its parent's, is not);
        // addFkConstraint: a local foreign key too, but on a partitioned
        // table ("always inherit for partitioned tables, never for legacy
        // inheritance").
        connoinherit: match contype {
            ConType::PrimaryKey | ConType::Unique | ConType::Exclusion => true,
            ConType::ForeignKey => interp
                .pg_class
                .get(&relid)
                .is_some_and(|c| c.relkind != RelKind::Partitioned),
            _ => false,
        },
        conperiod: period,
    });
    if matches!(
        contype,
        ConType::PrimaryKey | ConType::Unique | ConType::Exclusion
    ) {
        let table_ns = interp
            .pg_class
            .get(&relid)
            .map(|c| c.relnamespace)
            .ok_or_else(|| {
                DdlError::Internal(format!(
                    "constraint backing index expects pg_class row for relid={relid} to be registered"
                ))
            })?;
        let indexrelid = PgClassOid::from_nonzero(interp.alloc_oid()?);
        let relkind = RelKind::index_on(interp.pg_class.get(&relid).map(|c| c.relkind));
        interp.insert_pg_class(PgClass {
            oid: indexrelid,
            relname: conname,
            relnamespace: table_ns,
            relkind,
            reltype: None,
        });
        super::super::acl::index_created(interp, indexrelid, relid);
        // The INCLUDE columns follow the key columns.
        let indnkeyatts = conkey.len() as i16;
        let indkey: Vec<i16> = conkey.iter().chain(&include).copied().collect();
        // Without a written definition (a LIKE copy, whose caller copies the
        // source's), each column's own collation and default operator class.
        let (indclass, indcollation) = match index_def.as_ref() {
            Some(def) => (def.indclass.clone(), def.indcollation.clone()),
            None => {
                let am = if period { "gist" } else { "btree" };
                conkey
                    .iter()
                    .map(|&a| {
                        let attr = interp
                            .attributes_of(relid)
                            .iter()
                            .find(|att| att.attnum == a);
                        (
                            attr.and_then(|att| {
                                crate::ddl::opclass::default_opclass_id(interp, att.atttypid, am)
                            }),
                            attr.and_then(|att| att.attcollation),
                        )
                    })
                    .unzip()
            }
        };
        interp.insert_pg_index(PgIndex {
            indexrelid,
            indrelid: relid,
            indnatts: indkey.len() as i16,
            indnkeyatts,
            // An exclusion constraint's index is not a unique one.
            indisunique: contype != ConType::Exclusion,
            indisprimary: matches!(contype, ConType::PrimaryKey),
            // A WITHOUT OVERLAPS key's GiST index backs an exclusion
            // constraint too.
            indisexclusion: contype == ConType::Exclusion || period,
            indkey,
            indexprs: index_def
                .as_ref()
                .map(|d| d.indexprs.clone())
                .unwrap_or_default(),
            indpred: index_def.as_ref().and_then(|d| d.indpred.clone()),
            indcollation,
            indclass,
        });
        // index_create: indimmediate = !deferrable (before the partition
        // clones copy it).
        if deferrable {
            interp.nonimmediate_indexes.insert(indexrelid);
        }
        if let Some(def) = index_def {
            if def.am != "btree" {
                interp.index_access_methods.insert(indexrelid, def.am);
            }
            interp.index_keys.insert(indexrelid, def.keys);
        }
        if !index_only {
            super::partidx::propagate_new_index(interp, relid, indexrelid)?;
        } else if interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Partitioned)
            && !super::inherit::children_of(interp, relid).is_empty()
        {
            interp.invalid_indexes.insert(indexrelid);
        }
    }
    Ok(oid)
}

/// index_check_primary_key (index.c): a table has at most one primary key.
pub(super) fn check_no_primary_key(interp: &PgCatalog, relid: PgClassOid) -> Result<(), DdlError> {
    if interp
        .pg_index
        .values()
        .any(|i| i.indrelid == relid && i.indisprimary)
    {
        return Err(DdlError::Parse(format!(
            "multiple primary keys for table \"{}\" are not allowed",
            relname_of(interp, relid)
        )));
    }
    Ok(())
}

/// An index's key columns, without its INCLUDE columns.
pub(super) fn key_columns(index: &PgIndex) -> &[i16] {
    let n = usize::try_from(index.indnkeyatts).unwrap_or(0);
    &index.indkey[..n.min(index.indkey.len())]
}

/// DefineIndex (indexcmds.c): a unique index on a partitioned table must
/// contain every partition key column, under the key's collation, and the
/// key may not be an expression. `collations` / `classes` are the index
/// columns' (a column is covered only under the key's collation, by an
/// operator class whose equality is the key's; an unknown class matches).
pub(crate) fn check_unique_covers_partition_key(
    interp: &PgCatalog,
    relid: PgClassOid,
    key: &[i16],
    collations: &[Option<crate::oid::PgCollationOid>],
    classes: &[Option<crate::oid::PgOpclassOid>],
    label: &str,
) -> Result<(), DdlError> {
    let Some(part_key) = interp.partition_keys.get(&relid) else {
        return Ok(());
    };
    let part_collations = super::partbound::partition_key_collations(interp, relid);
    let eq_ops = super::partbound::partition_key_eqops(interp, relid);
    let covered = |(i, pk): (usize, &i16)| {
        let collation = part_collations.get(i).copied().flatten();
        let ptkey_eqop = eq_ops.get(i).copied().flatten();
        key.iter().zip(collations).enumerate().any(|(j, (k, c))| {
            let idx_eqop = classes
                .get(j)
                .copied()
                .flatten()
                .and_then(|class| crate::ddl::indexes::index_eq_operator(interp, class));
            k == pk
                && *c == collation
                && match (ptkey_eqop, idx_eqop) {
                    (Some(p), Some(x)) => p == x,
                    _ => true,
                }
        })
    };
    // DefineIndex walks the key in order: an expression, or a column the
    // index misses, fails there.
    for (i, &pk) in part_key.iter().enumerate() {
        if pk == 0 {
            return Err(DdlError::Parse(format!(
                "unsupported {label} constraint with partition key definition ({label} \
                 constraints cannot be used when partition keys include expressions.)"
            )));
        }
        if covered((i, &pk)) {
            continue;
        }
        let column = interp
            .attributes_of(relid)
            .iter()
            .find(|a| a.attnum == pk)
            .map(|a| a.attname.clone())
            .unwrap_or_default();
        return Err(DdlError::Parse(format!(
            "{label} constraint on partitioned table must include all partitioning columns \
             ({label} constraint on table \"{}\" lacks column \"{column}\" which is part of the \
             partition key.)",
            relname_of(interp, relid)
        )));
    }
    Ok(())
}

/// The key columns of an `EXCLUDE (elem WITH op, ...)` constraint: each
/// element's attnum (`0` for an expression) and the names PG's
/// `ChooseIndexColumnNames` uses for the default constraint name.
fn exclusion_keys(
    interp: &PgCatalog,
    relid: PgClassOid,
    c: &typedpg_pg_query::ast::Constraint,
) -> Result<(Vec<i16>, Vec<String>), DdlError> {
    let mut attnums = Vec::new();
    let mut names = Vec::new();
    for pair in &c.exclusions {
        let Some(ast::Node::List(l)) = pair.as_ref() else {
            continue;
        };
        let Some(ast::Node::IndexElem(elem)) = l.items.first().and_then(|n| n.as_ref()) else {
            continue;
        };
        if elem.name.is_empty() {
            // An expression that is a plain column is the column.
            attnums.push(
                crate::ddl::indexes::expression_column(interp, relid, elem.expr.as_ref())
                    .unwrap_or(0),
            );
            // ChooseIndexColumnNames → FigureIndexColname.
            names.push(crate::ddl::indexes::figure_index_colname(
                elem.expr.as_ref(),
            ));
        } else {
            let attnum = interp
                .attribute_by_name(relid, &elem.name)
                .map(|a| a.attnum)
                .ok_or_else(|| {
                    DdlError::Parse(format!(
                        "column \"{}\" named in key does not exist",
                        elem.name
                    ))
                })?;
            attnums.push(attnum);
            names.push(elem.name.clone());
        }
    }
    // DefineIndex: nor may its expressions or predicate read a virtual
    // generated column.
    let exprs: Vec<Option<&typedpg_pg_query::ast::Node>> = c
        .exclusions
        .iter()
        .filter_map(|pair| match pair.as_ref()? {
            ast::Node::List(l) => match l.items.first()?.as_ref()? {
                ast::Node::IndexElem(elem) => elem.expr.is_some().then_some(elem.expr.as_ref()),
                _ => None,
            },
            _ => None,
        })
        .chain(c.where_clause.is_some().then_some(c.where_clause.as_ref()))
        .collect();
    crate::ddl::indexes::check_index_columns(
        interp,
        relid,
        &[],
        &exprs,
        crate::ddl::indexes::IndexUse::Constraint,
    )?;
    Ok((attnums, names))
}

/// The relation's persistence: `p` (permanent), `u` (unlogged) or `t` (temporary).
pub(crate) fn persistence(interp: &PgCatalog, relid: PgClassOid) -> char {
    interp.relpersistence.get(&relid).copied().unwrap_or('p')
}

/// ATAddForeignKeyConstraint: a permanent table references only
/// permanent tables, an unlogged one permanent or unlogged ones, a
/// temporary one only temporary ones.
pub(super) fn check_fk_persistence(
    interp: &PgCatalog,
    relid: PgClassOid,
    c: &typedpg_pg_query::ast::Constraint,
) -> Result<(), DdlError> {
    // The referenced table (its errors are resolve_fk_target's to report).
    let Some(target) = c
        .pktable
        .as_ref()
        .and_then(|rv| crate::ddl::util::lookup_relation(interp, rv).ok())
        .map(|(_, oid)| oid)
    else {
        return Ok(());
    };
    let msg = match (persistence(interp, relid), persistence(interp, target)) {
        ('p', t) if t != 'p' => {
            "constraints on permanent tables may reference only permanent tables"
        }
        ('u', 't') => {
            "constraints on unlogged tables may reference only permanent or unlogged tables"
        }
        ('t', t) if t != 't' => {
            "constraints on temporary tables may reference only temporary tables"
        }
        _ => return Ok(()),
    };
    Err(DdlError::UnsupportedDdl(msg.into()))
}

/// ATAddForeignKeyConstraint: what a foreign key may do over generated
/// columns — no action that writes the referencing column (per the SQL
/// standard), and no virtual column at all.
pub(super) fn check_fk_generated_columns(
    interp: &PgCatalog,
    relid: PgClassOid,
    c: &typedpg_pg_query::ast::Constraint,
    fk_attnums: &[i16],
) -> Result<(), DdlError> {
    for &attnum in fk_attnums {
        let generated = interp
            .attributes_of(relid)
            .iter()
            .find(|a| a.attnum == attnum)
            .and_then(|a| a.attgenerated);
        if generated.is_some() {
            if matches!(c.fk_upd_action.as_str(), "n" | "d" | "c") {
                return Err(DdlError::Parse(
                    "invalid ON UPDATE action for foreign key constraint containing generated \
                     column"
                        .into(),
                ));
            }
            if matches!(c.fk_del_action.as_str(), "n" | "d") {
                return Err(DdlError::Parse(
                    "invalid ON DELETE action for foreign key constraint containing generated \
                     column"
                        .into(),
                ));
            }
        }
        if generated == Some(crate::pg_catalog::AttGenerated::Virtual) {
            return Err(DdlError::UnsupportedDdl(
                "foreign key constraints on virtual generated columns are not supported".into(),
            ));
        }
    }
    Ok(())
}

/// Walk every CHECK / `GENERATED STORED` expression in a `CREATE TABLE` and
/// verify that the inferred type is compatible with the role of that
/// expression (boolean for CHECK, the column's type for generated).
///
/// Volatility is checked separately by [`crate::ddl::volatile`] before the
/// table is even built; this pass only runs once the table exists in the
/// catalog so the expression scope can resolve the column references.
pub(crate) fn validate_constraint_expressions(
    interp: &mut PgCatalog,
    class_oid: PgClassOid,
    relname: &str,
    stmt: &CreateStmt,
) -> Result<(), DdlError> {
    use crate::expr::{TypeGoal, infer_expr};
    use crate::nullability::NullabilityContext;
    use crate::param_collector::ParamCollector;
    use crate::pg_catalog::oid;
    use crate::qualified_name::QualifiedName;
    use crate::scope::Scope;

    let table_attrs = interp.attributes_of(class_oid).to_vec();
    let relnamespace = interp
        .pg_class
        .get(&class_oid)
        .map(|c| c.relnamespace)
        .ok_or_else(|| {
            DdlError::Internal(format!(
                "validate_constraint_expressions expects pg_class row for class_oid={class_oid} to be registered"
            ))
        })?;
    let nspname = interp
        .namespace_name(relnamespace)
        .map(str::to_owned)
        .unwrap_or_else(|| "public".to_owned());

    let mut scope = Scope::default();
    scope.add_dml_target(
        interp,
        relname,
        QualifiedName::new(nspname, relname.to_owned()),
        &table_attrs,
    );
    let null_ctx = NullabilityContext::default();
    let mut params = ParamCollector::default();

    // Column-level constraints — CHECK and GENERATED expressions live on
    // the ColumnDef's `constraints` list.
    for elt in &stmt.table_elts {
        let Some(ast::Node::ColumnDef(cd)) = elt.as_ref() else {
            continue;
        };
        if let Some(expr) = super::columns::column_default_expr(cd)
            && let Some(attr) = table_attrs.iter().find(|a| a.attname == cd.colname)
        {
            let default_type =
                crate::ddl::defaults::check_default(interp, expr, &cd.colname, attr.atttypid)?;
            // AddRelationNewConstraints stores no default that cooks to a
            // null constant: the column has none — not even an inherited
            // one, which this local DEFAULT overrides.
            let stored = (!crate::ddl::defaults::is_null_default(
                interp,
                expr,
                attr.atttypid,
                attr.atttypmod,
            ))
            .then_some(expr);
            if stored.is_some() {
                interp
                    .attr_default_types
                    .insert((class_oid, attr.attnum), default_type);
                interp.attr_default_exprs.insert(
                    (class_oid, attr.attnum),
                    super::check_inherit::StoredExpr::written(expr),
                );
            } else {
                interp.attr_default_types.remove(&(class_oid, attr.attnum));
                interp.attr_default_exprs.remove(&(class_oid, attr.attnum));
                if let Some(a) = interp
                    .pg_attribute
                    .get_mut(&class_oid)
                    .and_then(|attrs| attrs.iter_mut().find(|a| a.attnum == attr.attnum))
                {
                    a.atthasdef = false;
                }
            }
            crate::ddl::defaults::record_default_dependencies(
                interp,
                class_oid,
                attr.attnum,
                stored.flatten(),
            );
        }
        for c_node in &cd.constraints {
            let Some(ast::Node::Constraint(c)) = c_node.as_ref() else {
                continue;
            };
            match c.contype {
                ConstrType::ConstrCheck => {
                    if c.raw_expr.is_some() {
                        let expr = &c.raw_expr;
                        crate::ddl::expr_kind::check_expr_kind(
                            interp,
                            expr.as_ref(),
                            crate::ddl::expr_kind::ExprKind::CheckConstraint,
                        )?;
                        check_system_column_refs(interp, class_oid, expr.as_ref())?;
                        // Infer with no type goal so a non-bool result
                        // doesn't surface as a TypeMismatch — we want PG's
                        // exact wording (`argument of CHECK must be type
                        // boolean, not type X`).
                        let result = infer_expr(
                            expr.as_ref(),
                            crate::expr::Ctx::new(&scope, &null_ctx, interp),
                            &mut params,
                            TypeGoal::NONE,
                        )
                        .and_then(|r| {
                            r.check_unknown_value_coercion(
                                oid::BOOL,
                                crate::coerce::CoercionContext::Assignment,
                                interp,
                                expr.as_ref(),
                            )?;
                            Ok(r)
                        })
                        .map_err(|e| {
                            // Forward the analyzer's message verbatim so it
                            // can match PG's wording (e.g. `column "ghost"
                            // does not exist`); append the constraint
                            // location as supplementary detail.
                            DdlError::UnsupportedDdl(format!(
                                "{e} (in CHECK constraint on {})",
                                QualifiedName::new(relname, &cd.colname),
                            ))
                        })?;
                        if !crate::coerce::coerces_to_boolean(result.type_oid, interp) {
                            let typname = format_type_for_message(interp, result.type_oid);
                            return Err(DdlError::UnsupportedDdl(format!(
                                "argument of CHECK must be type boolean, not type {typname} \
                                 (CHECK constraint on {})",
                                QualifiedName::new(relname, &cd.colname),
                            )));
                        }
                    }
                }
                ConstrType::ConstrGenerated => {
                    if c.raw_expr.is_some()
                        && let Some(attr) = table_attrs.iter().find(|a| a.attname == cd.colname)
                    {
                        let cooked = super::generated::cook_generation_expr(
                            interp,
                            class_oid,
                            &cd.colname,
                            attr.atttypid,
                            attr.attgenerated
                                .unwrap_or(crate::pg_catalog::AttGenerated::Stored),
                            c.raw_expr.as_ref(),
                        )?;
                        cooked.record(interp, class_oid, attr.attnum);
                    }
                }
                _ => {}
            }
        }
    }

    // Table-level CHECK constraints — both `stmt.constraints` and
    // ColumnDef-shaped `Constraint` nodes inside `stmt.table_elts`.
    for elt in stmt.constraints.iter().chain(stmt.table_elts.iter()) {
        if let Some(ast::Node::Constraint(c)) = elt.as_ref()
            && c.contype == ConstrType::ConstrCheck
            && c.raw_expr.is_some()
        {
            let expr = &c.raw_expr;
            crate::ddl::expr_kind::check_expr_kind(
                interp,
                expr.as_ref(),
                crate::ddl::expr_kind::ExprKind::CheckConstraint,
            )?;
            check_system_column_refs(interp, class_oid, expr.as_ref())?;
            let result = infer_expr(
                expr.as_ref(),
                crate::expr::Ctx::new(&scope, &null_ctx, interp),
                &mut params,
                TypeGoal::NONE,
            )
            .and_then(|r| {
                r.check_unknown_value_coercion(
                    oid::BOOL,
                    crate::coerce::CoercionContext::Assignment,
                    interp,
                    expr.as_ref(),
                )?;
                Ok(r)
            })
            .map_err(|e| {
                DdlError::UnsupportedDdl(format!(
                    "{e} (in table-level CHECK constraint on \"{relname}\")"
                ))
            })?;
            if !crate::coerce::coerces_to_boolean(result.type_oid, interp) {
                let typname = format_type_for_message(interp, result.type_oid);
                return Err(DdlError::UnsupportedDdl(format!(
                    "argument of CHECK must be type boolean, not type {typname} \
                     (table-level CHECK constraint on \"{relname}\")"
                )));
            }
        }
    }

    Ok(())
}

pub(crate) fn drop_constraint(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: super::inherit::Recursion,
) -> Result<(), DdlError> {
    let conname = &cmd.name;
    let found_oid = interp
        .pg_constraint
        .values()
        .find(|c| c.conrelid == relid && &c.conname == conname)
        .map(|c| c.oid);
    if let Some(con) = found_oid
        .and_then(|oid| interp.pg_constraint.get(&oid))
        .filter(|c| c.contype == ConType::NotNull)
        .cloned()
    {
        return super::inherit::drop_not_null_constraint(interp, &con, rec);
    }
    if let Some(con) = found_oid
        .and_then(|oid| interp.pg_constraint.get(&oid))
        .filter(|c| c.contype == ConType::Check)
        .cloned()
    {
        return super::check_inherit::drop_check(interp, &con, rec);
    }
    // A constraint trigger's row goes only with its trigger (its internal
    // dependency, findDependentObjects).
    if let Some(oid) = found_oid
        .filter(|oid| interp.pg_constraint.get(oid).map(|c| c.contype) == Some(ConType::Trigger))
    {
        let relname = relname_of(interp, relid);
        let trigger = interp
            .triggers
            .get(&relid)
            .into_iter()
            .flatten()
            .find(|t| t.constraint == Some(oid))
            .map_or_else(String::new, |t| t.name.clone());
        return Err(DdlError::DependencyError(format!(
            "cannot drop constraint {conname} on table {relname} because trigger {trigger} on \
             table {relname} requires it (You can drop trigger {trigger} on table {relname} \
             instead.)"
        )));
    }
    let Some(oid) = found_oid else {
        if cmd.missing_ok {
            return Ok(());
        }
        let relname = interp
            .pg_class
            .get(&relid)
            .map(|c| c.relname.as_str())
            .unwrap_or("?");
        return Err(DdlError::DependencyError(format!(
            "constraint \"{conname}\" of relation \"{relname}\" does not exist"
        )));
    };

    // A partition's copy of a partitioned table's constraint goes only
    // with the parent's (dropconstraint_internal).
    if let Some(con) = interp.pg_constraint.get(&oid)
        && con.coninhcount > 0
        && !rec.recursing
    {
        return Err(DdlError::DependencyError(format!(
            "cannot drop inherited constraint \"{conname}\" of relation \"{}\"",
            relname_of(interp, relid)
        )));
    }

    // A local constraint whose index a plain partitioned index adopted:
    // the index goes only with its parent index (findDependentObjects,
    // DEPENDENCY_PARTITION_PRI). The index shares the constraint's name,
    // but a constraint without an index (a foreign key) may share an
    // unrelated index's name: the index must back this very constraint.
    if !rec.recursing
        && let Some(nsoid) = interp.pg_class.get(&relid).map(|c| c.relnamespace)
        && let Some(&idx_oid) = interp.class_by_qname.get(&(nsoid, conname.clone()))
        && super::partidx::backing_constraint(interp, idx_oid).is_some_and(|c| c.oid == oid)
        && let Some(parent) = super::partidx::parent_index_of(interp, idx_oid)
    {
        // Named as getObjectDescription does (quoted when they need it).
        let index_name = crate::ddl::depend::relation_display_name(interp, idx_oid);
        let parent_name = crate::ddl::depend::relation_display_name(interp, parent);
        return Err(DdlError::DependencyError(format!(
            "cannot drop index {index_name} because index {parent_name} requires it (You can \
             drop index {parent_name} instead.)"
        )));
    }

    // Refuse to drop a UNIQUE/PK constraint that an FK depends on.
    let is_pkey_or_unique = interp
        .pg_constraint
        .get(&oid)
        .is_some_and(|c| matches!(c.contype, ConType::PrimaryKey | ConType::Unique));
    let cascade = matches!(cmd.behavior, DropBehavior::DropCascade);
    if is_pkey_or_unique && !cascade {
        let target_set: std::collections::BTreeSet<i16> = interp
            .pg_constraint
            .get(&oid)
            .map(|c| c.conkey.iter().copied().collect())
            .unwrap_or_default();
        // The keys relying on the constraint's index (their `conindid`).
        let index = interp
            .pg_class
            .get(&relid)
            .and_then(|c| {
                interp
                    .class_by_qname
                    .get(&(c.relnamespace, conname.clone()))
            })
            .copied()
            .filter(|i| interp.pg_index.contains_key(i));
        let dependent: Option<(String, PgClassOid)> = match index {
            Some(index) => super::foreign_keys::fks_relying_on(interp, relid, &target_set, index)
                .first()
                .and_then(|fk| interp.pg_constraint.get(fk))
                .map(|c| (c.conname.clone(), c.conrelid)),
            None => interp.pg_constraint.values().find_map(|c| {
                if matches!(c.contype, ConType::ForeignKey)
                    && c.confrelid == Some(relid)
                    && c.confkey
                        .iter()
                        .copied()
                        .collect::<std::collections::BTreeSet<_>>()
                        == target_set
                {
                    Some((c.conname.clone(), c.conrelid))
                } else {
                    None
                }
            }),
        };
        if let Some((dep, dep_table)) = dependent {
            let relname = crate::ddl::depend::relation_display_name(interp, relid);
            // The foreign key depends on the constraint's index
            // (reportDependentObjects' DETAIL).
            return Err(DdlError::DependencyError(format!(
                "cannot drop constraint {conname} on table {relname} because other objects \
                 depend on it (constraint {dep} on table {} depends on index {conname})",
                crate::ddl::depend::relation_display_name(interp, dep_table)
            )));
        }
    }

    // A foreign key relying on a partition's copy of the constraint's index
    // depends on it too.
    if is_pkey_or_unique {
        let nsoid = interp.pg_class.get(&relid).map(|c| c.relnamespace);
        let index = nsoid.and_then(|ns| interp.class_by_qname.get(&(ns, conname.clone())).copied());
        let copy_fks = index
            .map(|i| super::partidx::fks_relying_on_copies(interp, i))
            .unwrap_or_default();
        if let Some(&(fk, copy)) = copy_fks.first() {
            if !cascade {
                let rel = |oid| crate::ddl::depend::relation_display_name(interp, oid);
                let (fk_name, table) = interp
                    .pg_constraint
                    .get(&fk)
                    .map(|c| (c.conname.clone(), rel(c.conrelid)))
                    .unwrap_or_default();
                return Err(DdlError::DependencyError(format!(
                    "cannot drop constraint {conname} on table {} because other objects depend \
                     on it (constraint {fk_name} on table {table} depends on index {})",
                    rel(relid),
                    rel(copy)
                )));
            }
            for (fk, _) in copy_fks {
                super::foreign_keys::drop_fk_cascaded(interp, fk);
            }
        }
    }

    // What else depends on the constraint: a query relying on a primary key
    // for its GROUP BY (check_functional_grouping's constraintDeps).
    let addr = crate::ddl::depend::ObjectAddress::new(
        crate::ddl::depend::PG_CONSTRAINT_RELID,
        oid.into_nonzero(),
        0,
    );
    let desc = crate::ddl::depend::describe(interp, addr);
    crate::ddl::depend::drop_dependents(interp, addr, &desc, cascade)?;

    // Drop the backing index (`<conname>` shares the relname with the
    // constraint for PK/UNIQUE/EXCLUDE) before dropping the constraint
    // itself — with CASCADE, the foreign keys referencing it go too.
    let has_index = is_pkey_or_unique
        || interp
            .pg_constraint
            .get(&oid)
            .is_some_and(|c| c.contype == ConType::Exclusion);
    if has_index {
        let nsoid = interp.pg_class.get(&relid).map(|c| c.relnamespace);
        if let Some(nsoid) = nsoid
            && let Some(idx_oid) = interp
                .class_by_qname
                .get(&(nsoid, conname.clone()))
                .copied()
            && matches!(
                interp.pg_class.get(&idx_oid).map(|c| c.relkind),
                Some(RelKind::Index | RelKind::PartitionedIndex)
            )
        {
            // The partitions' copies and their constraints go too.
            for child in super::partidx::child_indexes(interp, idx_oid) {
                let child_name = interp.pg_class.get(&child).map(|c| c.relname.clone());
                let child_table = interp.pg_index.get(&child).map(|i| i.indrelid);
                interp.pg_constraint.retain(|_, c| {
                    Some(c.conrelid) != child_table || Some(&c.conname) != child_name.as_ref()
                });
                interp.remove_pg_index(child);
                interp.remove_pg_class(child);
            }
            if cascade {
                let key: std::collections::BTreeSet<i16> = interp
                    .pg_constraint
                    .get(&oid)
                    .map(|c| c.conkey.iter().copied().collect())
                    .unwrap_or_default();
                for fk in super::foreign_keys::fks_relying_on(interp, relid, &key, idx_oid) {
                    super::foreign_keys::drop_fk_cascaded(interp, fk);
                }
            }
            interp.remove_pg_index(idx_oid);
            interp.remove_pg_class(idx_oid);
            let obj = crate::oid::PgGenericOid::from_nonzero(idx_oid.into_nonzero());
            interp.remove_dependencies_of(crate::pg_catalog::PG_CLASS_RELID, obj);
            interp.remove_dependencies_on(crate::pg_catalog::PG_CLASS_RELID, obj);
        }
    }

    interp.pg_constraint.remove(&oid);
    super::foreign_keys::drop_fk_clones(interp, oid);
    Ok(())
}

pub(crate) fn add_constraint(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cmd: &AlterTableCmd,
    rec: super::inherit::Recursion,
) -> Result<(), DdlError> {
    let Some(def) = cmd.def.as_ref() else {
        return Ok(());
    };
    let ast::Node::Constraint(c) = def else {
        return Ok(());
    };
    if interp.pg_class.get(&relid).map(|cls| cls.relkind) == Some(RelKind::ForeignTable) {
        check_foreign_table_constraint(c)?;
    }
    // ALTER TABLE ONLY: a constraint index isn't built on the partitions
    // (DefineIndex under ONLY).
    add_constraint_node(interp, relid, c, &cmd.name, rec, !rec.recurse)
}

/// transformTableConstraint / transformColumnDefinition: a foreign table
/// has no index, so no primary key, unique or exclusion constraint, and no
/// foreign key either.
pub(crate) fn check_foreign_table_constraint(
    c: &typedpg_pg_query::ast::Constraint,
) -> Result<(), DdlError> {
    let what = match c.contype {
        ConstrType::ConstrPrimary => "primary key",
        ConstrType::ConstrUnique => "unique",
        ConstrType::ConstrExclusion => "exclusion",
        ConstrType::ConstrForeign => "foreign key",
        _ => return Ok(()),
    };
    Err(DdlError::UnsupportedDdl(format!(
        "{what} constraints are not supported on foreign tables"
    )))
}

/// The constraints written inline on an `ALTER TABLE ... ADD COLUMN`
/// definition (PRIMARY KEY, UNIQUE, CHECK, REFERENCES): like
/// `transformColumnDefinition`, attach the column as the constraint's key and
/// add each as if by `ADD CONSTRAINT` — a foreign key with the statement's
/// recursion (`recurse`: no ONLY), which a partitioned table's partitions
/// take.
pub(crate) fn add_column_constraints(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    cd: &typedpg_pg_query::ast::ColumnDef,
    recurse: bool,
) -> Result<(), DdlError> {
    let colname_node = Some(typedpg_pg_query::ast::Node::String(NodeBox::new(
        typedpg_pg_query::ast::String {
            sval: cd.colname.clone(),
        },
    )));
    let only_here = super::inherit::Recursion {
        recurse: false,
        recursing: false,
    };
    for mut c in fold_constraint_attrs(&cd.constraints)? {
        match c.contype {
            ConstrType::ConstrPrimary | ConstrType::ConstrUnique => {
                c.keys = vec![colname_node.clone()];
            }
            ConstrType::ConstrForeign => {
                c.fk_attrs = vec![colname_node.clone()];
                let rec = super::inherit::Recursion {
                    recurse,
                    recursing: false,
                };
                add_constraint_node(interp, relid, &c, &cd.colname, rec, false)?;
                continue;
            }
            ConstrType::ConstrCheck => {
                // The column reaches the children, and so does its CHECK.
                let rec = super::inherit::Recursion {
                    recurse: true,
                    recursing: false,
                };
                add_constraint_node(interp, relid, &c, &cd.colname, rec, false)?;
                continue;
            }
            _ => continue,
        }
        add_constraint_node(interp, relid, &c, &cd.colname, only_here, false)?;
    }
    Ok(())
}

/// `ADD CONSTRAINT` of one constraint node (`ATExecAddConstraint`).
fn add_constraint_node(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    c: &typedpg_pg_query::ast::Constraint,
    cmd_name: &str,
    rec: super::inherit::Recursion,
    index_only: bool,
) -> Result<(), DdlError> {
    // `ADD {PRIMARY KEY | UNIQUE} USING INDEX idx` turns an existing unique
    // index into the constraint (ATExecAddIndexConstraint).
    if !c.indexname.is_empty() {
        return add_index_constraint(interp, relid, c);
    }
    let (include, include_names) = include_attnums(interp, relid, c)?;

    if c.contype == ConstrType::ConstrExclusion {
        let (keys, names) = exclusion_keys(interp, relid, c)?;
        let conname = ConName::from_explicit(
            &c.conname,
            ConName::Relation {
                addition: crate::ddl::util::index_name_addition(
                    &[names.as_slice(), include_names.as_slice()].concat(),
                ),
                label: "excl",
            },
        )
        .resolve(interp, relid);
        emit_constraint_with_backing_index(
            interp,
            relid,
            conname,
            ConType::Exclusion,
            keys,
            None,
            Vec::new(),
            c.deferrable,
            include.clone(),
            false,
            index_only,
            Some(c),
        )?;
    }

    if c.contype == ConstrType::ConstrPrimary {
        let pk_cols: Vec<String> = c
            .keys
            .iter()
            .filter_map(|k| {
                if let Some(ast::Node::String(s)) = k.as_ref() {
                    Some(s.sval.clone())
                } else {
                    None
                }
            })
            .collect();
        check_key_column_list(interp, relid, c, &pk_cols)?;
        // ATPrepAddPrimaryKey: a primary key's columns get not-null
        // constraints.
        for col in &pk_cols {
            super::inherit::require_pk_not_null(interp, relid, col, rec.recurse)?;
        }
        let attnums: Vec<i16> = pk_cols
            .iter()
            .filter_map(|n| {
                interp
                    .attributes_of(relid)
                    .iter()
                    .find(|a| &a.attname == n)
                    .map(|a| a.attnum)
            })
            .collect();
        if !attnums.is_empty() {
            let conname = ConName::from_explicit(
                &c.conname,
                ConName::Relation {
                    addition: String::new(),
                    label: "pkey",
                },
            )
            .resolve(interp, relid);
            emit_constraint_with_backing_index(
                interp,
                relid,
                conname,
                ConType::PrimaryKey,
                attnums,
                None,
                Vec::new(),
                c.deferrable,
                include.clone(),
                c.without_overlaps,
                index_only,
                Some(c),
            )?;
        }
    }

    if c.contype == ConstrType::ConstrUnique {
        let cols: Vec<String> = c
            .keys
            .iter()
            .filter_map(|k| match k.as_ref()? {
                ast::Node::String(s) => Some(s.sval.clone()),
                _ => None,
            })
            .collect();
        check_key_column_list(interp, relid, c, &cols)?;
        if let Some(missing) = cols
            .iter()
            .find(|n| interp.attribute_by_name(relid, n).is_none())
        {
            return Err(DdlError::Parse(format!(
                "column \"{missing}\" named in key does not exist"
            )));
        }
        let attnums: Vec<i16> = cols
            .iter()
            .filter_map(|n| {
                interp
                    .attributes_of(relid)
                    .iter()
                    .find(|a| &a.attname == n)
                    .map(|a| a.attnum)
            })
            .collect();
        if !attnums.is_empty() {
            let conname = ConName::from_explicit(
                &c.conname,
                ConName::Relation {
                    addition: crate::ddl::util::index_name_addition(
                        &[cols.as_slice(), include_names.as_slice()].concat(),
                    ),
                    label: "key",
                },
            )
            .resolve(interp, relid);
            emit_constraint_with_backing_index(
                interp,
                relid,
                conname,
                ConType::Unique,
                attnums,
                None,
                Vec::new(),
                c.deferrable,
                include.clone(),
                c.without_overlaps,
                index_only,
                Some(c),
            )?;
        }
    }

    if c.contype == ConstrType::ConstrNotnull {
        let col_name = c
            .keys
            .first()
            .and_then(|k| {
                if let Some(ast::Node::String(s)) = k.as_ref() {
                    Some(s.sval.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| cmd_name.to_owned());
        // transformTableConstraint.
        if c.is_no_inherit
            && interp.pg_class.get(&relid).map(|r| r.relkind) == Some(RelKind::Partitioned)
        {
            return Err(DdlError::UnsupportedDdl(
                "not-null constraints on partitioned tables cannot be NO INHERIT".into(),
            ));
        }
        let spec = super::inherit::NotNullSpec {
            name: (!c.conname.is_empty()).then_some(c.conname.as_str()),
            no_inherit: c.is_no_inherit,
            not_valid: c.skip_validation,
        };
        super::inherit::add_not_null(interp, relid, &col_name, spec, rec)?;
    }

    if c.contype == ConstrType::ConstrCheck && c.raw_expr.is_some() {
        let expr = &c.raw_expr;
        // No volatility walk for CHECK — PG accepts volatile expressions at
        // DDL time, only the type-must-be-bool check below has teeth.
        validate_check_expression_for_table(interp, relid, expr.as_ref())?;
        // ATRewriteTables validates a new constraint over a table's rows
        // (validateCheckConstraint), planning it first: what the planner
        // folds of it fails the statement, rows or not.
        if !c.skip_validation
            && c.is_enforced
            && interp.pg_class.get(&relid).map(|r| r.relkind) == Some(RelKind::Table)
            && let Some(Err(e)) = crate::expr::with_plan_time_checks(|| {
                crate::ddl::volatile::infer_over_relation(interp, relid, expr.as_ref(), None)
            })
        {
            return Err(DdlError::UnsupportedDdl(e.to_string()));
        }
        // Emit pg_constraint row for the CHECK so future inspections see it.
        let conname = ConName::from_explicit(
            &c.conname,
            ConName::Constraint {
                addition: check_name_addition(interp, relid, expr.as_ref()),
                label: "check",
            },
        )
        .resolve(interp, relid);
        super::check_inherit::add_check(
            interp,
            relid,
            &conname,
            expr.as_ref(),
            c.is_no_inherit,
            rec,
            check_conkey(interp, relid, expr.as_ref()),
            super::check_inherit::CheckFlags {
                enforced: c.is_enforced,
                valid: c.initially_valid,
            },
        )?;
    }

    if c.contype == ConstrType::ConstrForeign {
        // FK column list lives in `fk_attrs`, not `keys` (which is empty
        // for FK constraints — `keys` is only used by PK/UNIQUE).
        let column_names: Vec<String> = c
            .fk_attrs
            .iter()
            .filter_map(|k| match k.as_ref()? {
                ast::Node::String(s) => Some(s.sval.clone()),
                _ => None,
            })
            .collect();
        let default_name = ConName::Constraint {
            addition: crate::ddl::util::index_name_addition(&column_names),
            label: "fkey",
        };
        super::foreign_keys::add_foreign_key(
            interp,
            relid,
            c,
            &column_names,
            default_name,
            false,
            rec.recurse,
        )?;
    }

    Ok(())
}

/// `ALTER TABLE t ADD [CONSTRAINT name] {PRIMARY KEY | UNIQUE} USING INDEX
/// idx` (`ATExecAddIndexConstraint`, index.c `index_constraint_create`):
/// the unique index becomes the constraint's index — renamed to the
/// constraint name when one is given — and a PRIMARY KEY marks its columns
/// NOT NULL.
fn add_index_constraint(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    c: &typedpg_pg_query::ast::Constraint,
) -> Result<(), DdlError> {
    let nsoid = interp
        .pg_class
        .get(&relid)
        .map(|cls| cls.relnamespace)
        .ok_or_else(|| DdlError::Internal(format!("relation oid {relid} missing")))?;
    // transformIndexConstraint: the name in the table's schema
    // (get_relname_relid), opened as an index (index_open).
    let index_oid = interp
        .class_by_qname
        .get(&(nsoid, c.indexname.clone()))
        .copied()
        .ok_or_else(|| {
            DdlError::TableNotFound(format!("index \"{}\" does not exist", c.indexname))
        })?;
    if !interp.pg_index.contains_key(&index_oid) {
        return Err(DdlError::Parse(format!(
            "\"{}\" is not an index",
            c.indexname
        )));
    }
    let Some(index) = interp.pg_index.get(&index_oid).cloned() else {
        return Ok(());
    };
    // transformIndexConstraint: the index may not back a constraint yet.
    if interp.pg_constraint.values().any(|con| {
        con.conrelid == index.indrelid
            && con.conname == c.indexname
            && matches!(
                con.contype,
                ConType::PrimaryKey | ConType::Unique | ConType::Exclusion
            )
    }) {
        return Err(DdlError::UnsupportedDdl(format!(
            "index \"{}\" is already associated with a constraint",
            c.indexname
        )));
    }
    if index.indrelid != relid {
        return Err(DdlError::Parse(format!(
            "index \"{}\" does not belong to table \"{}\"",
            c.indexname,
            relname_of(interp, relid)
        )));
    }
    if interp.invalid_indexes.contains(&index_oid) {
        return Err(DdlError::Parse(format!(
            "index \"{}\" is not valid",
            c.indexname
        )));
    }
    let unusable = "Cannot create a primary key or unique constraint using such an index.";
    if !index.indisunique {
        return Err(DdlError::Parse(format!(
            "\"{}\" is not a unique index ({unusable})",
            c.indexname
        )));
    }
    if !index.indexprs.is_empty() {
        return Err(DdlError::Parse(format!(
            "index \"{}\" contains expressions ({unusable})",
            c.indexname
        )));
    }
    if index.indpred.is_some() {
        return Err(DdlError::Parse(format!(
            "\"{}\" is a partial index ({unusable})",
            c.indexname
        )));
    }
    if interp.nonimmediate_indexes.contains(&index_oid) && !c.deferrable {
        return Err(DdlError::UnsupportedDdl(format!(
            "\"{}\" is a deferrable index (Cannot create a non-deferrable constraint using a \
             deferrable index.)",
            c.indexname
        )));
    }
    if interp
        .index_access_methods
        .get(&index_oid)
        .is_some_and(|am| am != "btree")
    {
        return Err(DdlError::Parse(format!(
            "index \"{}\" is not a btree ({unusable})",
            c.indexname
        )));
    }
    // Each key column must have the default operator class, collation and
    // sort options.
    if let Some(keys) = interp.index_keys.get(&index_oid) {
        for (i, (&attnum, key)) in key_columns(&index).iter().zip(&keys.columns).enumerate() {
            let Some(attr) = interp
                .attributes_of(relid)
                .iter()
                .find(|a| a.attnum == attnum)
            else {
                continue;
            };
            let default_class =
                crate::ddl::opclass::default_opclass_id(interp, attr.atttypid, "btree");
            let opclass = index.indclass.get(i).copied().flatten();
            if (opclass.is_some() && opclass != default_class)
                || index.indcollation.get(i).copied().flatten() != attr.attcollation
                || !key.default_order
            {
                return Err(DdlError::Parse(format!(
                    "index \"{}\" column number {} does not have default sorting behavior \
                     ({unusable})",
                    c.indexname,
                    i + 1
                )));
            }
        }
    }
    // ATExecAddIndexConstraint.
    if interp.pg_class.get(&relid).map(|r| r.relkind) == Some(RelKind::Partitioned) {
        return Err(DdlError::UnsupportedDdl(
            "ALTER TABLE / ADD CONSTRAINT USING INDEX is not supported on partitioned tables"
                .into(),
        ));
    }
    let is_primary = c.contype == ConstrType::ConstrPrimary;
    if is_primary {
        // index_check_primary_key.
        check_no_primary_key(interp, relid)?;
        if interp
            .index_keys
            .get(&index_oid)
            .is_some_and(|k| k.nulls_not_distinct)
        {
            return Err(DdlError::Parse(
                "primary keys cannot use NULLS NOT DISTINCT indexes".into(),
            ));
        }
    }
    let conname = if c.conname.is_empty() {
        c.indexname.clone()
    } else {
        c.conname.clone()
    };
    if conname != c.indexname {
        // ATExecAddIndexConstraint renames the index to the constraint's
        // name first (RenameRelationInternal): a relation of the schema
        // already so named — the index of a same-named constraint, any
        // other relation — fails there.
        if interp
            .class_by_qname
            .get(&(nsoid, conname.clone()))
            .is_some_and(|&other| other != index_oid)
        {
            return Err(DdlError::DuplicateObject(format!(
                "relation \"{conname}\" already exists"
            )));
        }
        interp.rename_pg_class(index_oid, conname.clone(), nsoid);
    }
    // The fake UNIQUE row CREATE UNIQUE INDEX records for ON CONFLICT is
    // superseded by the real constraint.
    interp
        .pg_constraint
        .retain(|_, x| !(x.conrelid == relid && x.conname == c.indexname));
    if let Some(idx) = interp.pg_index.get_mut(&index_oid) {
        idx.indisprimary = is_primary;
    }
    // index_constraint_create: a DEFERRABLE constraint clears the adopted
    // index's indimmediate.
    if c.deferrable {
        interp.nonimmediate_indexes.insert(index_oid);
    }
    // transformIndexConstraint names the index's columns as the key, and
    // ATPrepAddPrimaryKey gives them not-null constraints.
    if is_primary {
        for attnum in key_columns(&index).iter().copied().filter(|&an| an > 0) {
            let colname = interp
                .attributes_of(relid)
                .iter()
                .find(|a| a.attnum == attnum)
                .map(|a| a.attname.clone())
                .unwrap_or_default();
            // The columns' not-null constraints are set as SET NOT NULL
            // sets them: an incompatible existing one is reported as it
            // reports it (set_attnotnull), not as ADD PRIMARY KEY (cols)
            // does (PostgreSQL 19).
            if let Some(con) = super::inherit::not_null_constraint(interp, relid, attnum) {
                let relname = relname_of(interp, relid);
                if con.connoinherit {
                    return Err(DdlError::Parse(format!(
                        "cannot change NO INHERIT status of NOT NULL constraint \"{}\" on \
                         relation \"{relname}\" (You might need to make the existing constraint \
                         inheritable using ALTER TABLE ... ALTER CONSTRAINT ... INHERIT.)",
                        con.conname
                    )));
                }
                if !con.convalidated {
                    return Err(DdlError::Parse(format!(
                        "incompatible NOT VALID constraint \"{}\" on relation \"{relname}\" (You \
                         might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT.)",
                        con.conname
                    )));
                }
            }
            let inherited = super::inherit::not_null_constraint(interp, relid, attnum)
                .filter(|con| !con.conislocal)
                .map(|con| con.oid);
            super::inherit::require_pk_not_null(interp, relid, &colname, true)?;
            // ... and, as SET NOT NULL does, an inherited one becomes local
            // too (still inherited), in a partition as in a plain child.
            if let Some(con) = inherited.and_then(|oid| interp.pg_constraint.get_mut(&oid)) {
                con.conislocal = true;
            }
        }
    }
    // index_constraint_create inserts the row without checking the name:
    // one the table's constraints already use trips pg_constraint's unique
    // index.
    if interp
        .pg_constraint
        .values()
        .any(|x| x.conrelid == relid && x.conname == conname)
    {
        return Err(DdlError::DuplicateObject(
            "duplicate key value violates unique constraint \
             \"pg_constraint_conrelid_contypid_conname_index\""
                .into(),
        ));
    }
    let oid = PgConstraintOid::from_nonzero(interp.alloc_oid()?);
    interp.insert_pg_constraint(PgConstraint {
        oid,
        conname,
        conrelid: relid,
        contype: if is_primary {
            ConType::PrimaryKey
        } else {
            ConType::Unique
        },
        conkey: key_columns(&index).to_vec(),
        confrelid: None,
        confkey: Vec::new(),
        conislocal: true,
        coninhcount: 0,
        conenforced: true,
        convalidated: true,
        // index_constraint_create: a local index constraint is NO INHERIT.
        connoinherit: true,
        conperiod: false,
    });
    Ok(())
}

/// scanNSItemForColumn under EXPR_KIND_CHECK_CONSTRAINT: a CHECK
/// constraint may read no system column but `tableoid`.
fn check_system_column_refs(
    interp: &PgCatalog,
    relid: PgClassOid,
    expr: Option<&typedpg_pg_query::ast::Node>,
) -> Result<(), DdlError> {
    let Some(inner) = expr else {
        return Ok(());
    };
    // A column by name, or selected from the whole row (`(t).ctid`).
    let names = inner
        .nodes()
        .filter_map(|(n, ..)| match n {
            typedpg_pg_query::NodeRef::ColumnRef(cr) => cr
                .fields
                .last()
                .and_then(|n| crate::ddl::util::node_string(n.as_ref())),
            _ => None,
        })
        .chain(
            crate::ddl::util::relation_row_selections(interp, relid, expr)
                .into_iter()
                .map(|(_, field)| field),
        );
    for name in names {
        if name != "tableoid"
            && interp.attribute_by_name(relid, name).is_none()
            && crate::pg_catalog::SYSTEM_COLUMNS
                .iter()
                .any(|(n, ..)| *n == name)
        {
            return Err(DdlError::Parse(format!(
                "system column \"{name}\" reference in check constraint is invalid"
            )));
        }
    }
    Ok(())
}

/// Run a CHECK expression through the analyzer in the scope of `relid`
/// and verify its result type is boolean. Used by ALTER TABLE ADD
/// CONSTRAINT (the CREATE TABLE path uses [`validate_constraint_expressions`]
/// which sees the full `CreateStmt` shape).
fn validate_check_expression_for_table(
    interp: &PgCatalog,
    relid: PgClassOid,
    expr: Option<&typedpg_pg_query::ast::Node>,
) -> Result<(), DdlError> {
    use crate::expr::{TypeGoal, infer_expr};
    use crate::nullability::NullabilityContext;
    use crate::param_collector::ParamCollector;
    use crate::pg_catalog::oid;
    use crate::qualified_name::QualifiedName;
    use crate::scope::Scope;

    let class = interp
        .pg_class
        .get(&relid)
        .ok_or_else(|| DdlError::TableNotFound(format!("relation oid {relid}")))?;
    let nspname = interp
        .namespace_name(class.relnamespace)
        .map(str::to_owned)
        .unwrap_or_else(|| "public".to_owned());
    let relname = class.relname.clone();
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

    crate::ddl::expr_kind::check_expr_kind(
        interp,
        expr,
        crate::ddl::expr_kind::ExprKind::CheckConstraint,
    )?;
    check_system_column_refs(interp, relid, expr)?;
    let result = infer_expr(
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
    // PG's message first, verbatim; the constraint after it.
    .map_err(|e| DdlError::UnsupportedDdl(format!("{e} (CHECK constraint on \"{relname}\")")))?;
    if !crate::coerce::coerces_to_boolean(result.type_oid, interp) {
        let typname = format_type_for_message(interp, result.type_oid);
        return Err(DdlError::UnsupportedDdl(format!(
            "argument of CHECK must be type boolean, not type {typname} \
             (CHECK constraint on \"{relname}\")"
        )));
    }
    Ok(())
}

/// Copy what `LIKE source INCLUDING CONSTRAINTS / INDEXES / STATISTICS` asks
/// for onto the freshly-created relation (`transformTableLikeClause` /
/// `expandTableLikeClause`): CHECK constraints keep their names, indexes are
/// cloned (`generateClonedIndexStmt`) under names chosen like
/// `ChooseIndexName` — `<rel>_pkey`, `<rel>_<cols>_key` for constraint
/// indexes, `<rel>_<cols>_idx` otherwise — and statistics objects are
/// cloned too ([`crate::ddl::statistics::clone_for_like`]).
pub(crate) fn copy_like_constraints(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    relname: &str,
    like: &super::merge::LikeCopy,
) -> Result<(), DdlError> {
    use super::merge::{LIKE_CONSTRAINTS, LIKE_INDEXES};
    use crate::ddl::util::{choose_relation_name, index_name_addition};

    let source_attrs = interp.attributes_of(like.source).to_vec();
    let new_attnum = |interp: &PgCatalog, attnum: i16| -> i16 {
        source_attrs
            .iter()
            .find(|a| a.attnum == attnum)
            .and_then(|a| interp.attribute_by_name(relid, &a.attname))
            .map(|a| a.attnum)
            .unwrap_or(0)
    };

    if like.options & LIKE_CONSTRAINTS != 0 {
        let mut checks: Vec<PgConstraint> = interp
            .pg_constraint
            .values()
            .filter(|c| c.conrelid == like.source && c.contype == ConType::Check)
            .cloned()
            .collect();
        checks.sort_by_key(|c| c.oid);
        for c in checks {
            // expandTableLikeClause → StoreRelCheck.
            super::check_inherit::check_no_inherit_allowed(interp, relid, c.connoinherit)?;
            let conkey = c.conkey.iter().map(|&an| new_attnum(interp, an)).collect();
            let oid = PgConstraintOid::from_nonzero(interp.alloc_oid()?);
            if let Some(def) = interp.check_defs.get(&c.oid).cloned() {
                interp.check_defs.insert(oid, def);
            }
            interp.insert_pg_constraint(PgConstraint {
                oid,
                conname: c.conname,
                conrelid: relid,
                contype: ConType::Check,
                conkey,
                confrelid: None,
                confkey: Vec::new(),
                conislocal: true,
                coninhcount: 0,
                conenforced: c.conenforced,
                // expandTableLikeClause: valid if enforced, its validation
                // skipped (the new table is empty) — NOT VALID or not.
                convalidated: c.conenforced,
                connoinherit: c.connoinherit,
                conperiod: false,
            });
            // StoreRelCheck → recordDependencyOnExpr, over the new table.
            crate::ddl::depend::record_check_constraint(interp, oid);
        }
    }

    if like.options & LIKE_INDEXES != 0 {
        let nsoid = interp
            .pg_class
            .get(&relid)
            .map(|c| c.relnamespace)
            .ok_or_else(|| DdlError::Internal(format!("LIKE target relid={relid} missing")))?;
        let mut indexes: Vec<PgIndex> = interp
            .pg_index
            .values()
            .filter(|i| i.indrelid == like.source)
            .cloned()
            .collect();
        indexes.sort_by_key(|i| i.indexrelid);
        for idx in indexes {
            let idxname = relname_of(interp, idx.indexrelid);
            let backing = interp
                .pg_constraint
                .values()
                .find(|c| {
                    c.conrelid == like.source
                        && c.conname == idxname
                        && matches!(
                            c.contype,
                            ConType::PrimaryKey | ConType::Unique | ConType::Exclusion
                        )
                })
                .map(|c| (c.contype, c.conperiod));
            let indkey: Vec<i16> = idx
                .indkey
                .iter()
                .map(|&an| if an == 0 { 0 } else { new_attnum(interp, an) })
                .collect();
            // generateClonedIndexStmt copies the source index's column
            // names (indexcolname), which ChooseIndexName reads.
            let colnames = crate::ddl::indexes::relcache_index_attnames(interp, idx.indexrelid);
            let addition = index_name_addition(&colnames);
            match backing {
                Some((contype, period)) => {
                    let name = match contype {
                        ConType::PrimaryKey => crate::ddl::util::choose_constraint_index_name(
                            interp, nsoid, relname, "", "pkey",
                        ),
                        // ChooseIndexName: an index with exclusion operators —
                        // an exclusion constraint's, or a temporal UNIQUE's
                        // (WITHOUT OVERLAPS), whose operators
                        // generateClonedIndexStmt copies.
                        ConType::Exclusion | ConType::Unique
                            if contype == ConType::Exclusion || period =>
                        {
                            crate::ddl::util::choose_constraint_index_name(
                                interp, nsoid, relname, &addition, "excl",
                            )
                        }
                        _ => crate::ddl::util::choose_constraint_index_name(
                            interp, nsoid, relname, &addition, "key",
                        ),
                    };
                    let nkey = key_columns(&idx).len();
                    let oid = emit_constraint_with_backing_index(
                        interp,
                        relid,
                        name,
                        contype,
                        indkey[..nkey].to_vec(),
                        None,
                        Vec::new(),
                        // generateClonedIndexStmt copies the constraint's
                        // deferrability.
                        interp.nonimmediate_indexes.contains(&idx.indexrelid),
                        indkey[nkey..].to_vec(),
                        period,
                        false,
                        None,
                    )?;
                    let conname = interp.pg_constraint.get(&oid).map(|c| c.conname.clone());
                    copy_index_details(interp, idx.indexrelid, relid, conname.as_deref());
                    if let Some(index) =
                        conname.and_then(|n| interp.class_by_qname.get(&(nsoid, n)).copied())
                    {
                        interp.index_attnames.insert(index, colnames);
                    }
                }
                None => {
                    let name = choose_relation_name(interp, nsoid, relname, &addition, "idx");
                    let indexrelid = PgClassOid::from_nonzero(interp.alloc_oid()?);
                    let relkind = RelKind::index_on(interp.pg_class.get(&relid).map(|c| c.relkind));
                    interp.insert_pg_class(PgClass {
                        oid: indexrelid,
                        relname: name,
                        relnamespace: nsoid,
                        relkind,
                        reltype: None,
                    });
                    super::super::acl::index_created(interp, indexrelid, relid);
                    let source = idx.indexrelid;
                    interp.insert_pg_index(PgIndex {
                        indexrelid,
                        indrelid: relid,
                        indkey,
                        ..idx
                    });
                    copy_index_details_to(interp, source, indexrelid);
                    interp.index_attnames.insert(indexrelid, colnames);
                }
            }
        }
    }

    if like.options & super::merge::LIKE_STATISTICS != 0 {
        crate::ddl::statistics::clone_for_like(interp, like.source, relid)?;
    }
    Ok(())
}

/// generateClonedIndexStmt: a LIKE copy of an index keeps its access
/// method, its key columns' operator classes (`indclass`), collations
/// (`indcollation`) and options, and its expressions and predicate.
fn copy_index_details_to(interp: &mut PgCatalog, source: PgClassOid, index: PgClassOid) {
    if let Some(src) = interp.pg_index.get(&source).cloned()
        && let Some(copy) = interp.pg_index.get_mut(&index)
    {
        copy.indexprs = src.indexprs;
        copy.indpred = src.indpred;
        copy.indclass = src.indclass;
        copy.indcollation = src.indcollation;
    }
    crate::ddl::depend::record_index_opclasses(interp, index);
    crate::ddl::depend::record_index_expressions(interp, index);
    if let Some(am) = interp.index_access_methods.get(&source).cloned() {
        interp.index_access_methods.insert(index, am);
    }
    if let Some(keys) = interp.index_keys.get(&source).cloned() {
        interp.index_keys.insert(index, keys);
    }
}

/// [`copy_index_details_to`] for the index of the constraint `conname` of
/// `relid`.
fn copy_index_details(
    interp: &mut PgCatalog,
    source: PgClassOid,
    relid: PgClassOid,
    conname: Option<&str>,
) {
    let Some(conname) = conname else {
        return;
    };
    let index = interp
        .pg_index
        .values()
        .find(|i| i.indrelid == relid && relname_of(interp, i.indexrelid) == conname)
        .map(|i| i.indexrelid);
    if let Some(index) = index {
        copy_index_details_to(interp, source, index);
    }
}
