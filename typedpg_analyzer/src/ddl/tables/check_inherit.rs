//! Inheritance of CHECK constraints. A CHECK constraint that isn't `NO
//! INHERIT` propagates to every inheritance child and partition, where it
//! is merged with a same-named constraint of the same expression
//! (`MergeCheckConstraint`, `MergeWithExistingConstraint` in heap.c) and
//! counted in `coninhcount`; dropping and renaming it recurse the same way
//! (`dropconstraint_internal`, `rename_constraint_internal`).

use super::*;

/// The parts of a CHECK constraint's `pg_constraint` row the analyzer
/// needs beyond [`PgConstraint`]: the expression and `connoinherit`.
#[derive(Clone, Debug)]
pub(crate) struct CheckDef {
    pub(crate) expr: StoredExpr,
    pub(crate) no_inherit: bool,
    /// What the expression's operators and functions resolved to when the
    /// constraint was created (PG keeps them by OID), and the types of its
    /// literals: see [`CheckDef::cook`]. `None` until then — and then
    /// nothing in it is trusted.
    pub(crate) trusted: Option<crate::nonnull::TrustedNodes>,
}

impl CheckDef {
    /// A definition not resolved yet.
    pub(crate) fn new(expr: StoredExpr, no_inherit: bool) -> CheckDef {
        CheckDef {
            expr,
            no_inherit,
            trusted: None,
        }
    }

    /// Resolve the expression over the row of `relid` as it is created
    /// (under the search path then in effect), unless it already was (a
    /// copy of a parent's or a LIKE source's constraint keeps what that
    /// one resolved to).
    pub(crate) fn cook(&mut self, interp: &PgCatalog, relid: PgClassOid) {
        if self.trusted.is_none()
            && let StoredExpr::Written(expr) = &self.expr
        {
            self.trusted = Some(
                crate::ddl::volatile::trusted_over_relation(interp, relid, (**expr).as_ref())
                    .unwrap_or_default(),
            );
        }
    }
}

/// A CHECK constraint's `conenforced` / `convalidated` as it is added.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CheckFlags {
    pub(crate) enforced: bool,
    pub(crate) valid: bool,
}

impl CheckFlags {
    /// The flags of a constraint written in CREATE TABLE: valid (the table
    /// is empty) unless NOT ENFORCED.
    pub(crate) fn created(enforced: bool) -> Self {
        CheckFlags {
            enforced,
            valid: enforced,
        }
    }
}

/// An expression kept from the DDL that wrote it: a CHECK constraint, a
/// column default or generation expression, a statistics expression. PG
/// compares two of them on their transformed trees: see [`same_stored`].
#[derive(Clone, Debug)]
pub(crate) enum StoredExpr {
    Written(Box<Option<typedpg_pg_query::ast::Node>>),
    /// A serial column's `nextval()` of its own sequence.
    Serial(PgClassOid, i16),
}

impl StoredExpr {
    pub(crate) fn written(expr: Option<&typedpg_pg_query::ast::Node>) -> Self {
        StoredExpr::Written(Box::new(expr.cloned()))
    }

    /// Whether `other` is this expression as written (`equal()` on the
    /// parse trees, source locations aside): a verbatim copy.
    pub(crate) fn same_as_written(&self, other: &StoredExpr) -> bool {
        use typedpg_pg_query::Equal;
        match (self, other) {
            (StoredExpr::Written(a), StoredExpr::Written(b)) => a.equal(b),
            (StoredExpr::Serial(r1, a1), StoredExpr::Serial(r2, a2)) => r1 == r2 && a1 == a2,
            _ => false,
        }
    }
}

/// Whether two stored expressions, over relations `rel_a` and `rel_b`, are
/// `equal()` once transformed (see [`crate::ddl::cooked`]) — coerced to
/// `target` (a column default's type) when given.
pub(crate) fn same_stored(
    interp: &PgCatalog,
    (rel_a, a): (PgClassOid, &StoredExpr),
    (rel_b, b): (PgClassOid, &StoredExpr),
    target: Option<PgTypeOid>,
) -> bool {
    match (a, b) {
        (StoredExpr::Written(a), StoredExpr::Written(b)) => crate::ddl::cooked::same_written(
            interp,
            (rel_a, (**a).as_ref()),
            (rel_b, (**b).as_ref()),
            target,
        ),
        (StoredExpr::Serial(r1, a1), StoredExpr::Serial(r2, a2)) => r1 == r2 && a1 == a2,
        _ => false,
    }
}

/// ALTER COLUMN TYPE rebuilds the CHECK constraints reading the column
/// from their definitions, over the new type: what each resolved to is
/// what both resolutions agree on (a comparison stays trusted only if it
/// is still the built-in one), the literals typed anew.
pub(crate) fn recook_checks_reading(interp: &mut PgCatalog, relid: PgClassOid, attnum: i16) {
    let oids: Vec<PgConstraintOid> = interp
        .pg_constraint
        .values()
        .filter(|c| {
            c.conrelid == relid && c.contype == ConType::Check && c.conkey.contains(&attnum)
        })
        .map(|c| c.oid)
        .collect();
    for oid in oids {
        let Some(mut def) = interp.check_defs.get(&oid).cloned() else {
            continue;
        };
        let StoredExpr::Written(expr) = &def.expr else {
            continue;
        };
        let now = crate::ddl::volatile::trusted_over_relation(interp, relid, (**expr).as_ref())
            .unwrap_or_default();
        def.trusted = Some(match def.trusted.take() {
            Some(before) => crate::nonnull::TrustedNodes {
                nodes: before.nodes.intersection(&now.nodes).copied().collect(),
                literal_types: now.literal_types,
                // A call still resolving to the routine it did.
                calls: now
                    .calls
                    .into_iter()
                    .filter(|(l, p)| before.calls.get(l) == Some(p))
                    .collect(),
            },
            None => crate::nonnull::TrustedNodes::default(),
        });
        interp.check_defs.insert(oid, def);
    }
    // ATPostAlterTypeCleanup re-adds a NOT VALID constraint from its
    // definition — NOT VALID — and the re-add recurses: the descendants'
    // copies it re-creates are not valid either, whatever they were.
    let not_valid: Vec<String> = interp
        .pg_constraint
        .values()
        .filter(|c| {
            c.conrelid == relid
                && c.contype == ConType::Check
                && c.conislocal
                && !c.convalidated
                && c.conkey.contains(&attnum)
        })
        .map(|c| c.conname.clone())
        .collect();
    if not_valid.is_empty() {
        return;
    }
    for child in super::inherit::all_inheritors(interp, relid) {
        if child == relid {
            continue;
        }
        for c in interp.pg_constraint.values_mut() {
            if c.conrelid == child
                && c.contype == ConType::Check
                && !c.conislocal
                && not_valid.contains(&c.conname)
            {
                c.convalidated = false;
            }
        }
    }
}

/// Whether two CHECK constraints, of relations `rel_a` and `rel_b`, have
/// the same expression (`equal()` on the cooked trees).
pub(crate) fn same_expr(
    interp: &PgCatalog,
    (rel_a, a): (PgClassOid, Option<&CheckDef>),
    (rel_b, b): (PgClassOid, Option<&CheckDef>),
) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same_stored(interp, (rel_a, &a.expr), (rel_b, &b.expr), None),
        // A seeded constraint carries no expression: nothing to compare.
        _ => true,
    }
}

fn constraint_named(interp: &PgCatalog, relid: PgClassOid, name: &str) -> Option<PgConstraint> {
    interp
        .pg_constraint
        .values()
        .find(|c| c.conrelid == relid && c.conname == name)
        .cloned()
}

/// `relispartition`: the relation is a partition of a partitioned table.
fn is_partition(interp: &PgCatalog, relid: PgClassOid) -> bool {
    interp.pg_inherits.iter().any(|i| {
        i.inhrelid == relid
            && interp
                .pg_class
                .get(&i.inhparent)
                .is_some_and(|c| c.relkind == RelKind::Partitioned)
    })
}

/// Map a CHECK's `conkey` from `from` to `to` by column name.
fn map_conkey(interp: &PgCatalog, from: PgClassOid, to: PgClassOid, conkey: &[i16]) -> Vec<i16> {
    conkey
        .iter()
        .filter_map(|&an| {
            let name = &interp
                .attributes_of(from)
                .iter()
                .find(|a| a.attnum == an)?
                .attname;
            interp.attribute_by_name(to, name).map(|a| a.attnum)
        })
        .collect()
}

/// StoreRelCheck (heap.c): a partitioned table holds no rows of its own,
/// so a NO INHERIT CHECK constraint on it makes no sense.
pub(crate) fn check_no_inherit_allowed(
    interp: &PgCatalog,
    relid: PgClassOid,
    no_inherit: bool,
) -> Result<(), DdlError> {
    if no_inherit && interp.pg_class.get(&relid).map(|c| c.relkind) == Some(RelKind::Partitioned) {
        return Err(DdlError::Parse(format!(
            "cannot add NO INHERIT constraint to partitioned table \"{}\"",
            relname_of(interp, relid)
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // one per pg_constraint column
fn insert_check(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    name: &str,
    conkey: Vec<i16>,
    def: Option<CheckDef>,
    conislocal: bool,
    coninhcount: i16,
    flags: CheckFlags,
) -> Result<(), DdlError> {
    check_no_inherit_allowed(interp, relid, def.as_ref().is_some_and(|d| d.no_inherit))?;
    let oid = PgConstraintOid::from_nonzero(interp.alloc_oid()?);
    interp.insert_pg_constraint(PgConstraint {
        oid,
        conname: name.to_owned(),
        conrelid: relid,
        contype: ConType::Check,
        conkey,
        confrelid: None,
        confkey: Vec::new(),
        conislocal,
        coninhcount,
        conenforced: flags.enforced,
        convalidated: flags.valid,
        connoinherit: def.as_ref().is_some_and(|d| d.no_inherit),
        conperiod: false,
    });
    if let Some(mut def) = def {
        def.cook(interp, relid);
        interp.check_defs.insert(oid, def);
        crate::ddl::depend::record_check_constraint(interp, oid);
    }
    Ok(())
}

/// A CHECK constraint the parents give a new table: (name, conkey on the
/// table, definition, how many parents contribute it, enforced by any of
/// them, the first parent giving it).
type InheritedCheck = (String, Vec<i16>, Option<CheckDef>, i16, bool, PgClassOid);

/// CREATE TABLE ... INHERITS / PARTITION OF: the parents' inheritable CHECK
/// constraints, merged by name (MergeCheckConstraint), then merged with the
/// table's own ones (MergeWithExistingConstraint).
pub(super) fn inherit_parent_checks(
    interp: &mut PgCatalog,
    relid: PgClassOid,
) -> Result<(), DdlError> {
    let mut parents: Vec<&PgInherits> = interp
        .pg_inherits
        .iter()
        .filter(|i| i.inhrelid == relid)
        .collect();
    parents.sort_by_key(|i| i.inhseqno);
    let parents: Vec<PgClassOid> = parents.iter().map(|i| i.inhparent).collect();

    let mut inherited: Vec<InheritedCheck> = Vec::new();
    for parent in parents {
        let mut checks: Vec<PgConstraint> = interp
            .pg_constraint
            .values()
            .filter(|c| c.conrelid == parent && c.contype == ConType::Check)
            .cloned()
            .collect();
        checks.sort_by_key(|c| c.oid);
        for con in checks {
            let def = interp.check_defs.get(&con.oid).cloned();
            if def.as_ref().is_some_and(|d| d.no_inherit) {
                continue;
            }
            match inherited.iter_mut().find(|e| e.0 == con.conname) {
                Some(e) => {
                    if !same_expr(interp, (e.5, e.2.as_ref()), (parent, def.as_ref())) {
                        return Err(DdlError::DuplicateObject(format!(
                            "check constraint name \"{}\" appears multiple times but with \
                             different expressions",
                            con.conname
                        )));
                    }
                    e.3 += 1;
                    // One ENFORCED parent makes the merged one ENFORCED.
                    e.4 |= con.conenforced;
                }
                None => {
                    let conkey = map_conkey(interp, parent, relid, &con.conkey);
                    inherited.push((con.conname.clone(), conkey, def, 1, con.conenforced, parent));
                }
            }
        }
    }

    let relname = relname_of(interp, relid);
    let partition = is_partition(interp, relid);
    for (name, conkey, def, count, enforced, parent) in inherited {
        let Some(local) = constraint_named(interp, relid, &name) else {
            insert_check(
                interp,
                relid,
                &name,
                conkey,
                def,
                false,
                count,
                CheckFlags::created(enforced),
            )?;
            continue;
        };
        let local_def = interp.check_defs.get(&local.oid);
        if local.contype != ConType::Check
            || !same_expr(interp, (relid, local_def), (parent, def.as_ref()))
        {
            return Err(DdlError::DuplicateObject(format!(
                "constraint \"{name}\" for relation \"{relname}\" already exists"
            )));
        }
        if local_def.is_some_and(|d| d.no_inherit) {
            return Err(DdlError::UnsupportedDdl(format!(
                "constraint \"{name}\" conflicts with inherited constraint on relation \
                 \"{relname}\""
            )));
        }
        // The local definition merging into an ENFORCED inherited one may
        // not be NOT ENFORCED.
        if !local.conenforced && enforced {
            return Err(DdlError::UnsupportedDdl(format!(
                "constraint \"{name}\" conflicts with NOT ENFORCED constraint on relation \
                 \"{relname}\""
            )));
        }
        if let Some(row) = interp.pg_constraint.get_mut(&local.oid) {
            row.coninhcount = count;
            // A partition's constraints are never local.
            if partition {
                row.conislocal = false;
            }
        }
    }
    Ok(())
}

/// `ALTER TABLE ... ADD [CONSTRAINT name] CHECK (...)` on `relid`
/// (ATAddCheckNNConstraint), recursing to the children unless NO INHERIT.
#[allow(clippy::too_many_arguments)]
pub(super) fn add_check(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    name: &str,
    expr: Option<&typedpg_pg_query::ast::Node>,
    no_inherit: bool,
    rec: super::inherit::Recursion,
    conkey: Vec<i16>,
    flags: CheckFlags,
) -> Result<(), DdlError> {
    let def = CheckDef::new(StoredExpr::written(expr), no_inherit);
    let relname = relname_of(interp, relid);
    if let Some(existing) = constraint_named(interp, relid, name) {
        // A local constraint merges only into a purely inherited one.
        let existing_def = interp.check_defs.get(&existing.oid).cloned();
        let same = existing.contype == ConType::Check
            && same_expr(interp, (relid, existing_def.as_ref()), (relid, Some(&def)));
        if !same || existing.conislocal || is_partition(interp, relid) {
            return Err(DdlError::DuplicateObject(format!(
                "constraint \"{name}\" for relation \"{relname}\" already exists"
            )));
        }
        if existing.coninhcount > 0 && no_inherit {
            return Err(DdlError::UnsupportedDdl(format!(
                "constraint \"{name}\" conflicts with inherited constraint on relation \
                 \"{relname}\""
            )));
        }
        check_merge_flags(&existing, flags, true, &relname)?;
        if let Some(row) = interp.pg_constraint.get_mut(&existing.oid) {
            row.conislocal = true;
            if flags.enforced && !row.conenforced {
                row.conenforced = true;
                row.convalidated = true;
            }
        }
        // Merged: the children already have it.
        return Ok(());
    }
    insert_check(
        interp,
        relid,
        name,
        conkey.clone(),
        Some(def.clone()),
        true,
        0,
        flags,
    )?;
    if no_inherit {
        return Ok(());
    }
    let children = super::inherit::children_of(interp, relid);
    if !rec.recurse && !children.is_empty() {
        return Err(DdlError::UnsupportedDdl(
            "constraint must be added to child tables too".into(),
        ));
    }
    for child in children {
        let child_key = map_conkey(interp, relid, child, &conkey);
        add_inherited_check(interp, child, name, &def, child_key, flags)?;
    }
    Ok(())
}

/// MergeWithExistingConstraint's validity and enforcement rules: a NOT
/// VALID existing constraint can't stand for a valid one, and an ENFORCED
/// inherited definition can't merge into a NOT ENFORCED one (nor a local
/// NOT ENFORCED one into an ENFORCED one).
fn check_merge_flags(
    existing: &PgConstraint,
    flags: CheckFlags,
    is_local: bool,
    relname: &str,
) -> Result<(), DdlError> {
    let name = &existing.conname;
    if flags.valid && existing.conenforced && !existing.convalidated {
        return Err(DdlError::UnsupportedDdl(format!(
            "constraint \"{name}\" conflicts with NOT VALID constraint on relation \"{relname}\""
        )));
    }
    if (!is_local && flags.enforced && !existing.conenforced)
        || (is_local && !flags.enforced && existing.conenforced)
    {
        return Err(DdlError::UnsupportedDdl(format!(
            "constraint \"{name}\" conflicts with NOT ENFORCED constraint on relation \
             \"{relname}\""
        )));
    }
    Ok(())
}

/// The recursive step of [`add_check`]: `is_local = false`, merging
/// allowed.
fn add_inherited_check(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    name: &str,
    def: &CheckDef,
    conkey: Vec<i16>,
    flags: CheckFlags,
) -> Result<(), DdlError> {
    let relname = relname_of(interp, relid);
    if let Some(existing) = constraint_named(interp, relid, name) {
        let existing_def = interp.check_defs.get(&existing.oid).cloned();
        if existing.contype != ConType::Check
            || !same_expr(interp, (relid, existing_def.as_ref()), (relid, Some(def)))
        {
            return Err(DdlError::DuplicateObject(format!(
                "constraint \"{name}\" for relation \"{relname}\" already exists"
            )));
        }
        if existing_def.is_some_and(|d| d.no_inherit) {
            return Err(DdlError::UnsupportedDdl(format!(
                "constraint \"{name}\" conflicts with non-inherited constraint on relation \
                 \"{relname}\""
            )));
        }
        check_merge_flags(&existing, flags, false, &relname)?;
        let partition = is_partition(interp, relid);
        if let Some(row) = interp.pg_constraint.get_mut(&existing.oid) {
            row.coninhcount += 1;
            // MergeWithExistingConstraint: a partition's constraint has a
            // single parent and is never local.
            if partition {
                row.coninhcount = 1;
                row.conislocal = false;
            }
        }
        return Ok(());
    }
    insert_check(
        interp,
        relid,
        name,
        conkey.clone(),
        Some(def.clone()),
        false,
        1,
        flags,
    )?;
    for child in super::inherit::children_of(interp, relid) {
        let child_key = map_conkey(interp, relid, child, &conkey);
        add_inherited_check(interp, child, name, def, child_key, flags)?;
    }
    Ok(())
}

/// DROP CONSTRAINT of a CHECK constraint (dropconstraint_internal).
pub(super) fn drop_check(
    interp: &mut PgCatalog,
    con: &PgConstraint,
    rec: super::inherit::Recursion,
) -> Result<(), DdlError> {
    if con.coninhcount > 0 && !rec.recursing {
        return Err(DdlError::DependencyError(format!(
            "cannot drop inherited constraint \"{}\" of relation \"{}\"",
            con.conname,
            relname_of(interp, con.conrelid)
        )));
    }
    interp.pg_constraint.remove(&con.oid);
    let def = interp.check_defs.remove(&con.oid);
    if def.is_some_and(|d| d.no_inherit) {
        return Ok(());
    }
    for child in super::inherit::children_of(interp, con.conrelid) {
        let Some(child_con) = constraint_named(interp, child, &con.conname)
            .filter(|c| c.contype == ConType::Check && c.coninhcount > 0)
        else {
            continue;
        };
        if rec.recurse && child_con.coninhcount == 1 && !child_con.conislocal {
            drop_check(interp, &child_con, rec.child())?;
        } else if let Some(row) = interp.pg_constraint.get_mut(&child_con.oid) {
            row.coninhcount -= 1;
            if !rec.recurse {
                row.conislocal = true;
            }
        }
    }
    Ok(())
}

/// RENAME CONSTRAINT of a CHECK constraint (rename_constraint_internal):
/// an inheritable one is renamed in every descendant too, and an inherited
/// one can only be renamed from its parent.
pub(crate) fn rename_check(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    old: &str,
    new: &str,
    recurse: bool,
) -> Result<(), DdlError> {
    rename_check_at(interp, relid, old, new, recurse, 0)
}

fn rename_check_at(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    old: &str,
    new: &str,
    recurse: bool,
    expected_parents: i16,
) -> Result<(), DdlError> {
    let Some(con) = constraint_named(interp, relid, old) else {
        return Ok(());
    };
    let no_inherit = interp
        .check_defs
        .get(&con.oid)
        .is_some_and(|d| d.no_inherit);
    if !no_inherit {
        if recurse {
            // find_all_inheritors: every descendant, with how many of its
            // parents are in the tree.
            let mut tree = vec![relid];
            let mut i = 0;
            while i < tree.len() {
                for child in super::inherit::children_of(interp, tree[i]) {
                    if !tree.contains(&child) {
                        tree.push(child);
                    }
                }
                i += 1;
            }
            for &child in &tree[1..] {
                let numparents = interp
                    .pg_inherits
                    .iter()
                    .filter(|h| h.inhrelid == child && tree.contains(&h.inhparent))
                    .count() as i16;
                rename_check_at(interp, child, old, new, false, numparents)?;
            }
        } else if expected_parents == 0 && !super::inherit::children_of(interp, relid).is_empty() {
            return Err(DdlError::DependencyError(format!(
                "inherited constraint \"{old}\" must be renamed in child tables too"
            )));
        }
    }
    if con.coninhcount > expected_parents {
        return Err(DdlError::DependencyError(format!(
            "cannot rename inherited constraint \"{old}\""
        )));
    }
    crate::ddl::alter::check_constraint_name_free(interp, relid, new, &relname_of(interp, relid))?;
    if let Some(row) = interp.pg_constraint.get_mut(&con.oid) {
        row.conname = new.to_owned();
    }
    Ok(())
}
