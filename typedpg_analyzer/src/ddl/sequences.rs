//! CREATE / ALTER SEQUENCE handlers.
//!
//! A sequence is registered as a `pg_class` row with `relkind = Sequence`.
//! The analyzer doesn't model the sequence's numeric state (START, INCREMENT,
//! …) — those options don't affect query typing, so they're accepted as
//! no-ops. DROP SEQUENCE is handled by `ddl/drop.rs` (sequences share the
//! relation-drop path with tables and views). RENAME / SET SCHEMA flow
//! through `ddl/alter.rs`.

use typedpg_pg_query::ast::{self, AlterSeqStmt, CreateSeqStmt};

use super::DdlError;
use super::util::{choose_relation_name, ensure_range_var, node_string, range_var_names};
use crate::oid::{PgClassOid, PgGenericOid, PgNamespaceOid};
use crate::pg_catalog::{
    DepType, PG_CLASS_RELID, PgAttribute, PgCatalog, PgClass, PgDepend, RelKind, oid,
};

/// `CREATE SEQUENCE [IF NOT EXISTS] name [options]`.
pub fn create_sequence(interp: &mut PgCatalog, stmt: &CreateSeqStmt) -> Result<(), DdlError> {
    let rv = stmt
        .sequence
        .as_ref()
        .ok_or_else(|| DdlError::Parse("CREATE SEQUENCE without relation".into()))?;

    let (nsoid, name) = ensure_range_var(interp, rv)?;

    if interp.class_by_qname.contains_key(&(nsoid, name.clone())) && stmt.if_not_exists {
        return Ok(());
    }
    super::util::check_relation_name_free(interp, nsoid, &name)?;
    let params = super::seqparams::init_params(interp, &stmt.options, None)?;

    let owner = super::roles::current_role(interp);
    let seq_oid = insert_sequence_relation(interp, nsoid, name, owner)?;
    if rv.relpersistence == "u" {
        interp.relpersistence.insert(seq_oid, 'u');
    }
    interp.sequence_params.insert(seq_oid, params);
    for opt in &stmt.options {
        apply_owned_by(interp, seq_oid, opt.as_ref())?;
    }
    Ok(())
}

/// Register a sequence relation: a `pg_class` row (relkind 'S') and the
/// three columns every PG sequence exposes to `SELECT * FROM seq`
/// (`last_value bigint`, `log_cnt bigint`, `is_called boolean`, all NOT
/// NULL — `DefineSequence` in `sequence.c`).
pub(crate) fn insert_sequence_relation(
    interp: &mut PgCatalog,
    nsoid: PgNamespaceOid,
    name: String,
    owner: super::roles::RoleId,
) -> Result<PgClassOid, DdlError> {
    let class_oid = PgClassOid::from_nonzero(interp.alloc_oid()?);
    interp.insert_pg_class(PgClass {
        oid: class_oid,
        relname: name,
        relnamespace: nsoid,
        relkind: RelKind::Sequence,
        reltype: None,
    });
    // A sequence of the temporary schema is temporary.
    if interp.temp_namespace == Some(nsoid) {
        interp.relpersistence.insert(class_oid, 't');
    }
    super::acl::relation_created(
        interp,
        class_oid,
        nsoid,
        owner,
        super::acl::DefaultAclClass::Sequence,
    );
    let columns = [
        ("last_value", oid::INT8),
        ("log_cnt", oid::INT8),
        ("is_called", oid::BOOL),
    ];
    for (i, (attname, atttypid)) in columns.into_iter().enumerate() {
        interp.insert_pg_attribute(PgAttribute {
            attrelid: class_oid,
            attname: attname.to_owned(),
            atttypid,
            attnum: (i + 1) as i16,
            attnotnull: true,
            atthasdef: false,
            attgenerated: None,
            atttypmod: None,
            attidentity: None,
            attcollation: None,
            attislocal: true,
            attinhcount: 0,
        });
    }
    Ok(class_oid)
}

/// The implicit sequence behind a `serial` column (`deptype = Auto`, as
/// with `OWNED BY`) or an identity column (`deptype = Internal`), named
/// `<table>_<column>_seq` like `transformColumnDefinition` /
/// `generateSerialExtraStmts` do (`ChooseRelationName`).
pub(crate) fn create_owned_sequence(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    attnum: i16,
    deptype: DepType,
    options: &[Option<typedpg_pg_query::ast::Node>],
    of_column_type: bool,
    owner: super::roles::RoleId,
) -> Result<(), DdlError> {
    let Some(class) = interp.pg_class.get(&relid).cloned() else {
        return Err(DdlError::Internal(format!("relation oid {relid} missing")));
    };
    let colname = interp
        .attributes_of(relid)
        .iter()
        .find(|a| a.attnum == attnum)
        .map(|a| a.attname.clone())
        .unwrap_or_default();
    // generateSerialExtraStmts: SEQUENCE NAME and LOGGED / UNLOGGED once
    // each (not sequence parameters, they are taken out first), and a
    // temporary table's sequence is temporary.
    let (mut name_given, mut logged_given) = (false, false);
    for opt in options {
        let Some(ast::Node::DefElem(de)) = opt.as_ref() else {
            continue;
        };
        let given = match de.defname.as_str() {
            "sequence_name" => &mut name_given,
            "logged" | "unlogged" => &mut logged_given,
            _ => continue,
        };
        if *given {
            return Err(DdlError::Parse("conflicting or redundant options".into()));
        }
        *given = true;
    }
    if logged_given && super::util::is_temp_relation(interp, relid) {
        return Err(DdlError::Parse(
            "cannot set logged status of a temporary sequence".into(),
        ));
    }
    // An identity's `SEQUENCE NAME` option names the sequence.
    let explicit_name = options.iter().find_map(|o| match o.as_ref() {
        Some(ast::Node::DefElem(de)) if de.defname == "sequence_name" => match de.arg.as_ref() {
            Some(ast::Node::List(l)) => {
                let parts: Vec<&str> = l
                    .items
                    .iter()
                    .filter_map(|n| node_string(n.as_ref()))
                    .collect();
                match parts.as_slice() {
                    [schema, name] => Some((Some((*schema).to_owned()), (*name).to_owned())),
                    [.., name] => Some((None, (*name).to_owned())),
                    [] => None,
                }
            }
            _ => None,
        },
        _ => None,
    });
    // A serial / identity sequence has its column's integer type (but a
    // LIKE copy's: CREATE SEQUENCE's default); its options are checked like
    // CREATE SEQUENCE's.
    let column_type = interp
        .attributes_of(relid)
        .iter()
        .find(|a| a.attnum == attnum)
        .filter(|_| of_column_type)
        .map_or(oid::INT8, |a| a.atttypid);
    let sequence_options: Vec<Option<typedpg_pg_query::ast::Node>> = options
        .iter()
        .filter(|o| {
            !matches!(o.as_ref(), Some(ast::Node::DefElem(de))
                if matches!(de.defname.as_str(), "sequence_name" | "generated" | "logged" | "unlogged"))
        })
        .cloned()
        .collect();
    let params = super::seqparams::init_column_params(interp, &sequence_options, column_type)?;
    let (nsoid, name) = match explicit_name {
        Some((schema, name)) => {
            let nsoid = match schema {
                Some(s) => super::util::existing_namespace(interp, &s)?,
                None => class.relnamespace,
            };
            super::util::check_relation_name_free(interp, nsoid, &name)?;
            (nsoid, name)
        }
        None => (
            class.relnamespace,
            choose_relation_name(interp, class.relnamespace, &class.relname, &colname, "seq"),
        ),
    };
    // generateSerialExtraStmts links the sequence with `OWNED BY
    // <sequence schema>.<table name>.<column>`: a `SEQUENCE NAME` in
    // another schema names a table of that schema, which process_owned_by
    // looks up and links instead.
    let mut owning = (relid, attnum);
    if nsoid != class.relnamespace {
        let schema = interp.namespace_name(nsoid).unwrap_or_default().to_owned();
        let rv = typedpg_pg_query::ast::RangeVar {
            schemaname: schema,
            relname: class.relname.clone(),
            inh: true,
            relpersistence: "p".to_owned(),
            ..Default::default()
        };
        let (_, other) = super::util::lookup_relation(interp, &rv)?;
        let Some(other_attnum) = interp.attribute_by_name(other, &colname).map(|a| a.attnum) else {
            return Err(DdlError::Parse(format!(
                "column \"{colname}\" of relation \"{}\" does not exist",
                class.relname
            )));
        };
        owning = (other, other_attnum);
    }
    let seq_oid = insert_sequence_relation(interp, nsoid, name, owner)?;
    // generateSerialExtraStmts: the sequence is as persistent as its table
    // (a temporary table's sequence is in the temporary schema), unless
    // LOGGED / UNLOGGED says otherwise.
    let unlogged = options.iter().find_map(|o| match o.as_ref() {
        Some(ast::Node::DefElem(de)) if de.defname == "logged" => Some(false),
        Some(ast::Node::DefElem(de)) if de.defname == "unlogged" => Some(true),
        _ => None,
    });
    if unlogged.unwrap_or(interp.relpersistence.get(&relid) == Some(&'u')) {
        interp.relpersistence.insert(seq_oid, 'u');
    }
    // An owned sequence belongs to its table's owner, not the current role
    // (`ATExecAddColumn` / `transformColumnDefinition` make it the table
    // owner's), and takes that role's sequence default privileges — both of
    // which `insert_sequence_relation` recorded.
    interp.sequence_params.insert(seq_oid, params);
    record_ownership(interp, seq_oid, owning.0, owning.1, deptype);
    if deptype == DepType::Auto {
        // serial's `DEFAULT nextval('<seq>')` depends on the sequence, and
        // filling the column runs its nextval.
        crate::ddl::defaults::record_default_sequence(interp, relid, attnum, seq_oid);
        interp.default_sequence_perms.insert(
            (relid, attnum),
            vec![(
                seq_oid,
                crate::ddl::acl::bits::USAGE | crate::ddl::acl::bits::UPDATE,
            )],
        );
    }
    Ok(())
}

fn record_ownership(
    interp: &mut PgCatalog,
    seq_oid: PgClassOid,
    relid: PgClassOid,
    attnum: i16,
    deptype: DepType,
) {
    let seq_obj = PgGenericOid::from_nonzero(seq_oid.into_nonzero());
    interp.pg_depend.retain(|d| {
        !(d.classid == PG_CLASS_RELID
            && d.objid == seq_obj
            && matches!(d.deptype, DepType::Auto | DepType::Internal))
    });
    interp.add_dependency(PgDepend {
        classid: PG_CLASS_RELID,
        objid: seq_obj,
        objsubid: 0,
        refclassid: PG_CLASS_RELID,
        refobjid: PgGenericOid::from_nonzero(relid.into_nonzero()),
        refobjsubid: attnum,
        deptype,
    });
}

/// Sequences owned by `relid` (or by its column `attnum`): the ones a DROP
/// TABLE / DROP COLUMN takes along (`OWNED BY`, serial, identity).
pub(crate) fn owned_sequences(
    interp: &PgCatalog,
    relid: PgClassOid,
    attnum: Option<i16>,
) -> Vec<PgClassOid> {
    owned_sequences_by(interp, relid, attnum, &[DepType::Auto, DepType::Internal])
}

/// A column that goes by a cascade (its type, the row type of a dropped
/// table, the function of its generation expression) takes the sequences
/// owned by it, with what depends on them (another column's `DEFAULT
/// nextval(...)`), as a direct DROP COLUMN does.
pub(crate) fn drop_sequences_owned_by_column(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    attnum: i16,
) -> Result<(), DdlError> {
    for seq in owned_sequences(interp, relid, Some(attnum)) {
        if interp.pg_class.contains_key(&seq) {
            crate::ddl::depend::cascade_delete(
                interp,
                crate::ddl::depend::ObjectAddress::relation(seq),
            )?;
        }
    }
    Ok(())
}

/// The identity sequence of column `attnum` (`deptype = Internal`).
pub(crate) fn identity_sequences(
    interp: &PgCatalog,
    relid: PgClassOid,
    attnum: i16,
) -> Vec<PgClassOid> {
    owned_sequences_by(interp, relid, Some(attnum), &[DepType::Internal])
}

fn owned_sequences_by(
    interp: &PgCatalog,
    relid: PgClassOid,
    attnum: Option<i16>,
    deptypes: &[DepType],
) -> Vec<PgClassOid> {
    let rel_obj = PgGenericOid::from_nonzero(relid.into_nonzero());
    let mut out: Vec<PgClassOid> = interp
        .iter_pg_depend()
        .filter(|d| {
            d.classid == PG_CLASS_RELID
                && d.refclassid == PG_CLASS_RELID
                && d.refobjid == rel_obj
                && attnum.is_none_or(|an| d.refobjsubid == an)
                && deptypes.contains(&d.deptype)
        })
        .filter_map(|d| PgClassOid::new(d.objid.get()))
        .filter(|oid| {
            interp
                .pg_class
                .get(oid)
                .is_some_and(|c| c.relkind == RelKind::Sequence)
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// `OWNED BY table.column` / `OWNED BY NONE` (CREATE / ALTER SEQUENCE).
fn apply_owned_by(
    interp: &mut PgCatalog,
    seq_oid: PgClassOid,
    opt: Option<&typedpg_pg_query::ast::Node>,
) -> Result<(), DdlError> {
    let Some(ast::Node::DefElem(de)) = opt else {
        return Ok(());
    };
    if de.defname != "owned_by" {
        return Ok(());
    }
    let parts: Vec<String> = match de.arg.as_ref() {
        Some(ast::Node::List(l)) => l
            .items
            .iter()
            .filter_map(|n| node_string(n.as_ref()))
            .map(str::to_owned)
            .collect(),
        _ => return Ok(()),
    };
    let seq_obj = PgGenericOid::from_nonzero(seq_oid.into_nonzero());
    let owner = if parts.len() == 1 {
        if !parts[0].eq_ignore_ascii_case("none") {
            return Err(DdlError::Parse(
                "invalid OWNED BY option (Specify OWNED BY table.column or OWNED BY NONE.)".into(),
            ));
        }
        None
    } else {
        // `process_owned_by` (sequence.c): the last name is the column, the
        // rest the (optionally qualified) table.
        let Some((col, rel)) = parts.split_last() else {
            return Ok(());
        };
        // makeRangeVarFromNameList: `[catalog.]schema.relation` — the
        // catalog is taken to be the current database, which the analyzer
        // has no name for.
        let (schema, relname) = match rel {
            [relname] => ("", relname.as_str()),
            [schema, relname] | [_, schema, relname] => (schema.as_str(), relname.as_str()),
            _ => {
                return Err(DdlError::Parse(format!(
                    "improper relation name (too many dotted names): {}",
                    rel.join(".")
                )));
            }
        };
        let rv = typedpg_pg_query::ast::RangeVar {
            schemaname: schema.to_owned(),
            relname: relname.to_owned(),
            inh: true,
            relpersistence: "p".to_owned(),
            ..Default::default()
        };
        let (_, table_oid) = super::util::lookup_relation(interp, &rv)?;
        let Some(table) = interp.pg_class.get(&table_oid).cloned() else {
            return Err(DdlError::Internal(format!(
                "relation oid {table_oid} missing"
            )));
        };
        // A sequence belongs to a table, foreign table or view, in its own
        // schema.
        if !matches!(
            table.relkind,
            RelKind::Table | RelKind::ForeignTable | RelKind::View | RelKind::Partitioned
        ) {
            return Err(DdlError::UnsupportedDdl(format!(
                "sequence cannot be owned by relation \"{}\" (This operation is not supported \
                 for {}.)",
                table.relname,
                table.relkind.plural()
            )));
        }
        if interp.pg_class.get(&seq_oid).map(|c| c.relnamespace) != Some(table.relnamespace) {
            return Err(DdlError::UnsupportedDdl(
                "sequence must be in same schema as table it is linked to".into(),
            ));
        }
        let Some(attnum) = interp.attribute_by_name(table.oid, col).map(|a| a.attnum) else {
            return Err(DdlError::Parse(format!(
                "column \"{col}\" of relation \"{relname}\" does not exist"
            )));
        };
        Some((table.oid, attnum))
    };
    // An identity column's sequence keeps its owner.
    check_not_identity_sequence(interp, seq_oid)?;
    match owner {
        Some((table, attnum)) => record_ownership(interp, seq_oid, table, attnum, DepType::Auto),
        None => interp.pg_depend.retain(|d| {
            !(d.classid == PG_CLASS_RELID && d.objid == seq_obj && d.deptype == DepType::Auto)
        }),
    }
    Ok(())
}

/// The table a sequence belongs to (`sequenceIsOwned` with AUTO or
/// INTERNAL): `(table, deptype)`.
pub(crate) fn sequence_owner(
    interp: &PgCatalog,
    seq_oid: PgClassOid,
) -> Option<(PgClassOid, DepType)> {
    let seq_obj = PgGenericOid::from_nonzero(seq_oid.into_nonzero());
    interp
        .iter_pg_depend()
        .find(|d| {
            d.classid == PG_CLASS_RELID
                && d.objid == seq_obj
                && d.refclassid == PG_CLASS_RELID
                && matches!(d.deptype, DepType::Auto | DepType::Internal)
        })
        .and_then(|d| Some((PgClassOid::new(d.refobjid.get())?, d.deptype)))
}

/// `Sequence "s" is linked to table "t".`
fn linked_detail(interp: &PgCatalog, seq_oid: PgClassOid, table: PgClassOid) -> String {
    let name = |oid: PgClassOid| {
        interp
            .pg_class
            .get(&oid)
            .map(|c| c.relname.clone())
            .unwrap_or_default()
    };
    format!(
        "Sequence \"{}\" is linked to table \"{}\".",
        name(seq_oid),
        name(table)
    )
}

/// process_owned_by: `cannot change ownership of identity sequence`.
fn check_not_identity_sequence(interp: &PgCatalog, seq_oid: PgClassOid) -> Result<(), DdlError> {
    if let Some((table, DepType::Internal)) = sequence_owner(interp, seq_oid) {
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot change ownership of identity sequence ({})",
            linked_detail(interp, seq_oid, table)
        )));
    }
    Ok(())
}

/// `ATExecChangeOwner`'s `RELKIND_SEQUENCE` check: a sequence a table owns
/// (a `serial` column's or an identity's) can't be given another owner by
/// itself — `ALTER TABLE t OWNER TO` moves it with the table instead.
pub(crate) fn check_sequence_owner_change(
    interp: &PgCatalog,
    relid: PgClassOid,
    new_owner: super::roles::RoleId,
) -> Result<(), DdlError> {
    if interp.pg_class.get(&relid).map(|c| c.relkind) != Some(RelKind::Sequence) {
        return Ok(());
    }
    if interp.owner_of(super::acl::AclObject::Relation(relid)) == new_owner {
        return Ok(());
    }
    let Some((table, _)) = sequence_owner(interp, relid) else {
        return Ok(());
    };
    let name = interp
        .pg_class
        .get(&relid)
        .map(|c| c.relname.clone())
        .unwrap_or_default();
    Err(DdlError::UnsupportedDdl(format!(
        "cannot change owner of sequence \"{name}\" ({})",
        linked_detail(interp, relid, table)
    )))
}

/// `ALTER SEQUENCE [IF EXISTS] name [options]`.
///
/// Every option (`RESTART`, `INCREMENT BY`, `MINVALUE`, …) is a no-op for
/// static type analysis — this handler only validates that the sequence
/// exists. RENAME TO and SET SCHEMA arrive as `RenameStmt` /
/// `AlterObjectSchemaStmt` instead and are handled in `ddl/alter.rs`.
pub fn alter_sequence(interp: &mut PgCatalog, stmt: &AlterSeqStmt) -> Result<(), DdlError> {
    let Some(rv) = stmt.sequence.as_ref() else {
        return Ok(());
    };
    let (_, name) = range_var_names(rv, interp);
    // RangeVarGetRelidExtended: a missing schema, then a missing relation
    // named as written.
    let seq_oid = match super::util::lookup_relation(interp, rv) {
        Ok((_, oid)) => oid,
        Err(_) if stmt.missing_ok => return Ok(()),
        Err(e) => return Err(e),
    };
    // validate_relation_as_sequence (sequence.c, PostgreSQL 19).
    let relkind = interp.pg_class.get(&seq_oid).map(|c| c.relkind);
    if relkind != Some(RelKind::Sequence) {
        return Err(DdlError::Parse(format!("\"{name}\" is not a sequence")));
    }
    let current = interp
        .sequence_params
        .get(&seq_oid)
        .copied()
        .unwrap_or(super::seqparams::SeqParams::defaults(oid::INT8));
    let params = super::seqparams::init_params(interp, &stmt.options, Some(current))?;
    interp.sequence_params.insert(seq_oid, params);
    for opt in &stmt.options {
        apply_owned_by(interp, seq_oid, opt.as_ref())?;
    }
    Ok(())
}
