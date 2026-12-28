//! CREATE TYPE / CREATE DOMAIN / ALTER TYPE DDL handlers.

use typedpg_pg_query::ast::{
    self, AlterDomainType, AlterEnumStmt, CoercionContext, CompositeTypeStmt, ConstrType,
    CreateCastStmt, CreateDomainStmt, CreateEnumStmt, CreateRangeStmt, DefineStmt, ObjectType,
    TypeName,
};

use crate::oid::{PgCastOid, PgClassOid, PgEnumOid, PgNamespaceOid, PgProcOid, PgTypeOid};
use crate::pg_catalog::{
    CastContext, CastMethod, PgAttribute, PgCast, PgClass, PgEnum, PgRange, PgType, RelKind,
    TypAlign, TypCategory, TypStorage, TypType,
};

use super::DdlError;
use super::util::{ensure_qualified_name, node_string};
use crate::pg_catalog::PgCatalog;

// ─── CREATE DOMAIN ──────────────────────────────────────────────────────────

pub fn create_domain(interp: &mut PgCatalog, stmt: &CreateDomainStmt) -> Result<(), DdlError> {
    let (nsoid, name) = ensure_qualified_name(interp, &stmt.domainname)?;
    let shell = claim_type_name(interp, nsoid, &name)?;

    let base_type_name = stmt
        .type_name
        .as_ref()
        .ok_or_else(|| DdlError::TypeNotFound("domain base type".into()))?;
    let base_type_oid = super::functions::typename_type_id(interp, base_type_name)?;
    let typtypmod = crate::typmod::encode(interp, base_type_oid, base_type_name)?;
    // DefineDomain: a domain is over a base, composite, enum, range or
    // multirange type or another domain — never a pseudo-type.
    if interp.pg_type.get(&base_type_oid).map(|t| t.typtype) == Some(TypType::Pseudo) {
        return Err(DdlError::UnsupportedDdl(format!(
            "\"{}\" is not a valid base type for a domain",
            super::util::type_name_to_string(base_type_name)
        )));
    }
    // The collation: COLLATE needs a collatable base type.
    let base_collation = interp
        .pg_type
        .get(&base_type_oid)
        .and_then(|t| t.typcollation);
    let domain_collation = match stmt.coll_clause.as_deref() {
        Some(coll) => {
            let resolved = super::collations::collation_of_clause(interp, &coll.collname)?;
            if base_collation.is_none() {
                return Err(DdlError::UnsupportedDdl(format!(
                    "collations are not supported by type {}",
                    super::util::format_type_for_message(interp, base_type_oid)
                )));
            }
            Some(resolved)
        }
        None => base_collation,
    };

    // Domains inherit their base type's category, but DefineDomain makes
    // them never preferred (`false, /* domain types are never preferred */`).
    let typcategory = interp
        .pg_type
        .get(&base_type_oid)
        .map_or(TypCategory::UserDefined, |t| t.typcategory);

    // `CREATE DOMAIN d AS T NOT NULL` lands in `stmt.constraints` as a
    // `Constraint { contype = CONSTR_NOTNULL }`. A DEFAULT is recorded only
    // as there (`domain_defaults`), not as a value.
    let mut constraints: Vec<DomainConstraint> = Vec::new();
    let mut saw_default = false;
    let mut has_default = false;
    let mut default_expr: Option<crate::ddl::tables::check_inherit::StoredExpr> = None;
    let mut default_sequences = Vec::new();
    let mut default_refs: Vec<super::depend::Reference> = Vec::new();
    let mut null_defined = false;
    let mut typ_not_null = false;
    for n in &stmt.constraints {
        let Some(ast::Node::Constraint(c)) = n.as_ref() else {
            continue;
        };
        // DefineDomain: which clauses a domain takes, and how often.
        let fail = |msg: &str| Err(DdlError::Parse(msg.to_owned()));
        match c.contype {
            ConstrType::ConstrDefault => {
                if saw_default {
                    return fail("multiple default expressions");
                }
                saw_default = true;
            }
            ConstrType::ConstrNotnull => {
                if null_defined {
                    return fail(if typ_not_null {
                        "redundant NOT NULL constraint definition"
                    } else {
                        "conflicting NULL/NOT NULL constraints"
                    });
                }
                if c.is_no_inherit {
                    return fail("not-null constraints for domains cannot be marked NO INHERIT");
                }
                typ_not_null = true;
                null_defined = true;
            }
            ConstrType::ConstrNull => {
                if null_defined && typ_not_null {
                    return fail("conflicting NULL/NOT NULL constraints");
                }
                typ_not_null = false;
                null_defined = true;
            }
            ConstrType::ConstrCheck if c.is_no_inherit => {
                return fail("check constraints for domains cannot be marked NO INHERIT");
            }
            ConstrType::ConstrUnique => {
                return fail("unique constraints not possible for domains");
            }
            ConstrType::ConstrPrimary => {
                return fail("primary key constraints not possible for domains");
            }
            ConstrType::ConstrExclusion => {
                return fail("exclusion constraints not possible for domains");
            }
            ConstrType::ConstrForeign => {
                return fail("foreign key constraints not possible for domains");
            }
            ConstrType::ConstrAttrDeferrable
            | ConstrType::ConstrAttrNotDeferrable
            | ConstrType::ConstrAttrDeferred
            | ConstrType::ConstrAttrImmediate => {
                return fail("specifying constraint deferrability not supported for domains");
            }
            ConstrType::ConstrGenerated | ConstrType::ConstrIdentity => {
                return fail("specifying GENERATED not supported for domains");
            }
            ConstrType::ConstrAttrEnforced | ConstrType::ConstrAttrNotEnforced => {
                return fail("specifying constraint enforceability not supported for domains");
            }
            _ => {}
        }
        // domainAddDefault: cooked like a column default named after the
        // domain, against the base type.
        if c.contype == ConstrType::ConstrDefault
            && let Some(expr) = c.raw_expr.as_ref().map(Some)
        {
            let (checked, refs) = super::depend::collect(|| {
                super::defaults::check_default(interp, expr, &name, base_type_oid, typtypmod)
            });
            checked?;
            default_refs = refs;
            default_refs.extend(super::depend::literal_coercion_references(
                interp,
                expr,
                base_type_oid,
            ));
            // DefineDomain stores no default that cooks to a NULL constant
            // (coerced to the base type and its typmod: a length coercion
            // keeps it an expression).
            has_default =
                !crate::ddl::defaults::is_null_default(interp, expr, base_type_oid, typtypmod);
            // DefineDomain stores no default that is a NULL constant: it
            // refers to nothing.
            if !has_default {
                default_refs.clear();
            }
            if has_default {
                default_expr = Some(crate::ddl::tables::check_inherit::StoredExpr::written(expr));
                crate::ddl::defaults::sequence_function_refs(interp, expr, &mut default_sequences);
            }
        }
        add_domain_constraint(interp, &name, base_type_oid, c, &mut constraints)?;
    }
    let typnotnull = constraints
        .iter()
        .any(|c| c.kind == DomainConstraintKind::NotNull);

    // DefineDomain: a domain stores its values like its base type.
    let domain_storage = interp
        .pg_type
        .get(&base_type_oid)
        .map_or(TypStorage::Plain, |t| t.typstorage);

    // DefineDomain: and separates them, in an array, like it.
    let typdelim = interp
        .pg_type
        .get(&base_type_oid)
        .map_or(',', |t| t.typdelim);

    let oid = new_type_oid(interp, shell)?;
    let phys = TypePhysical::of(interp, base_type_oid);
    interp.insert_pg_type(PgType {
        oid,
        typname: name.clone(),
        typnamespace: nsoid,
        typtype: TypType::Domain,
        typcategory,
        typispreferred: false,
        typrelid: None,
        typelem: None,
        typarray: None,
        typbasetype: Some(base_type_oid),
        typnotnull,
        typtypmod,
        typcollation: domain_collation,
        typstorage: domain_storage,
        typlen: phys.typlen,
        typbyval: phys.typbyval,
        typalign: phys.typalign,
        typsubscript: phys.typsubscript,
        typisdefined: true,
        typdelim,
    });

    // GenerateTypeDependencies: a domain depends on its base type.
    let owner = super::roles::current_role(interp);
    super::acl::type_created(interp, oid, nsoid, owner);
    super::depend::record(
        interp,
        super::depend::ObjectAddress::type_(oid),
        std::iter::once(super::depend::ObjectAddress::type_(base_type_oid)).chain(
            inherited_support_functions(interp, base_type_oid)
                .into_iter()
                .map(super::depend::ObjectAddress::proc),
        ),
        crate::pg_catalog::DepType::Normal,
    );
    // ... and on what its default refers to.
    super::depend::record_references(
        interp,
        super::depend::ObjectAddress::type_(oid),
        &default_refs,
        crate::pg_catalog::DepType::Normal,
    );
    super::depend::note_expr_type_use(
        interp,
        super::depend::ObjectAddress::type_(oid),
        super::depend::ExprTypeUse {
            refers: super::depend::type_references(&default_refs),
            results: Vec::new(),
        },
    );
    register_array_type(interp, nsoid, &name, oid)?;
    // DefineDomain: without a DEFAULT of its own, a domain over a domain
    // takes a copy of its base's (`typdefaultbin`), and depends on what it
    // refers to.
    if !saw_default
        && let Some(base_default) = interp.domain_default_exprs.get(&base_type_oid).cloned()
    {
        has_default = true;
        if let Some(perms) = interp
            .domain_default_sequence_perms
            .get(&base_type_oid)
            .cloned()
        {
            default_sequences = perms;
        }
        if let crate::ddl::tables::check_inherit::StoredExpr::Written(expr) = &base_default {
            let (_, refs) = super::depend::collect(|| {
                super::defaults::check_default(
                    interp,
                    (**expr).as_ref(),
                    &name,
                    base_type_oid,
                    typtypmod,
                )
            });
            super::depend::record_references(
                interp,
                super::depend::ObjectAddress::type_(oid),
                &refs,
                crate::pg_catalog::DepType::Normal,
            );
        }
        default_expr = Some(base_default);
    }
    if has_default {
        interp.domain_defaults.insert(oid);
        if let Some(expr) = default_expr {
            interp.domain_default_exprs.insert(oid, expr);
        }
        if !default_sequences.is_empty() {
            interp
                .domain_default_sequence_perms
                .insert(oid, default_sequences);
        }
    }
    interp.domain_constraints.insert(oid, constraints);
    record_domain_constraint_dependencies(interp, oid)?;
    Ok(())
}

/// The support functions a domain over `base` takes from it (DefineDomain:
/// the base type's output, send, typmod and analyze functions and its
/// subscripting handler — its input and receive are `domain_in` /
/// `domain_recv`), which it depends on: the ones the base type depends on,
/// but its input and receive functions.
fn inherited_support_functions(interp: &PgCatalog, base: PgTypeOid) -> Vec<PgProcOid> {
    use crate::pg_catalog::{DepType, PG_PROC_RELID, PG_TYPE_RELID};
    const CSTRING: PgTypeOid = PgTypeOid::from_raw(2275);
    const INTERNAL: PgTypeOid = PgTypeOid::from_raw(2281);
    let base = interp.unwrap_domain(base);
    // (Only a base type's are its own: a range type's are its canonical
    // and subtype-difference functions, an enum's or a composite's
    // built-in.)
    if interp.pg_type.get(&base).map(|t| t.typtype) != Some(TypType::Base) {
        return Vec::new();
    }
    let base_obj = crate::oid::PgGenericOid::from_nonzero(base.into_nonzero());
    interp
        .pg_depend
        .iter()
        .filter(|d| {
            d.classid == PG_TYPE_RELID
                && d.objid == base_obj
                && d.refclassid == PG_PROC_RELID
                && d.deptype == DepType::Normal
        })
        .filter_map(|d| interp.pg_proc.get(&PgProcOid::new(d.refobjid.get())?))
        .filter(|p| {
            let input = p.prorettype == base
                && matches!(p.proargtypes.first(), Some(&t) if t == CSTRING || t == INTERNAL);
            !input
        })
        .map(|p| p.oid)
        .collect()
}

/// A named domain constraint (`pg_constraint` row with `contypid` set).
#[derive(Clone, Debug)]
pub(crate) struct DomainConstraint {
    /// `pg_constraint.oid`: the identity `pg_depend` rows name.
    pub(crate) oid: crate::oid::PgGenericOid,
    pub(crate) name: String,
    pub(crate) kind: DomainConstraintKind,
    /// What a CHECK's expression refers to, until the constraint's
    /// dependencies are recorded.
    pub(crate) refs: Vec<super::depend::Reference>,
    /// NULL fails it: a NOT NULL, or a CHECK that is FALSE for a NULL
    /// `VALUE` (`CHECK (VALUE IS NOT NULL)`).
    pub(crate) rejects_null: bool,
    /// A CHECK keeping NULL elements out of the array `VALUE` is
    /// (`CHECK (array_position(VALUE, NULL) IS NULL)`).
    pub(crate) null_free_elements: bool,
    /// A CHECK keeping `VALUE` finite (`CHECK (isfinite(VALUE))`).
    pub(crate) finite: bool,
    /// The values and bounds a CHECK allows `VALUE` (`CHECK (VALUE IN
    /// ('a', 'b'))`, `CHECK (VALUE > 0)`), compared under the base type's
    /// collation (see [`crate::nonnull::checks::allowed_values`]).
    pub(crate) allowed: Option<crate::refine::Refinement>,
    /// A CHECK's expression as written, which `expression_planner` folds
    /// before it runs (a dead CASE branch needs no EXECUTE).
    pub(crate) expr: Option<crate::ddl::tables::check_inherit::StoredExpr>,
    /// What a CHECK's operators and functions resolved to when it was
    /// created (PG keeps them by OID).
    pub(crate) trusted: Option<crate::nonnull::TrustedNodes>,
    /// `pg_constraint.convalidated`: not added `NOT VALID`, or validated
    /// since. A value already of the domain type may break a constraint
    /// that is not validated, so inference over stored values ignores it
    /// (values being coerced to the domain are still checked).
    pub(crate) validated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DomainConstraintKind {
    NotNull,
    Check,
}

/// Validate and record one domain constraint (`domainAddCheckConstraint` /
/// `domainAddNotNullConstraint`, typecmds.c). Unnamed ones get PG's
/// generated names: `<domain>_not_null`, `<domain>_check` (numbered on
/// collision, `ChooseConstraintName`). Other constraint kinds (DEFAULT,
/// NULL) carry no name.
fn add_domain_constraint(
    interp: &mut PgCatalog,
    domain: &str,
    base_type: PgTypeOid,
    c: &typedpg_pg_query::ast::Constraint,
    existing: &mut Vec<DomainConstraint>,
) -> Result<(), DdlError> {
    let mut refs = Vec::new();
    let mut rejects_null = false;
    let mut null_free_elements = false;
    let mut finite = false;
    let mut allowed = None;
    let mut expr = None;
    let mut trusted = None;
    let kind = match c.contype {
        ConstrType::ConstrNotnull => {
            rejects_null = true;
            DomainConstraintKind::NotNull
        }
        ConstrType::ConstrCheck => {
            if let Some(raw) = c.raw_expr.as_ref() {
                let checked = check_domain_check_expression(interp, base_type, Some(raw))?;
                (refs, rejects_null, null_free_elements, finite, allowed) = (
                    checked.refs,
                    checked.rejects_null,
                    checked.null_free_elements,
                    checked.finite,
                    checked.allowed,
                );
                trusted = Some(checked.trusted);
                expr = Some(crate::ddl::tables::check_inherit::StoredExpr::written(
                    Some(raw),
                ));
            }
            DomainConstraintKind::Check
        }
        _ => return Ok(()),
    };
    // A second NOT NULL on a domain that has one is a no-op.
    if kind == DomainConstraintKind::NotNull
        && existing
            .iter()
            .any(|x| x.kind == DomainConstraintKind::NotNull)
    {
        return Ok(());
    }
    let name = if c.conname.is_empty() {
        let label = match kind {
            DomainConstraintKind::NotNull => "not_null",
            DomainConstraintKind::Check => "check",
        };
        let mut pass = 0;
        loop {
            let label = if pass == 0 {
                label.to_owned()
            } else {
                format!("{label}{pass}")
            };
            let candidate = super::util::make_object_name(domain, "", &label);
            if !existing.iter().any(|x| x.name == candidate) {
                break candidate;
            }
            pass += 1;
        }
    } else {
        if existing.iter().any(|x| x.name == c.conname) {
            return Err(DdlError::DuplicateObject(format!(
                "constraint \"{}\" for domain \"{domain}\" already exists",
                c.conname
            )));
        }
        c.conname.clone()
    };
    let oid = crate::oid::PgGenericOid::from_nonzero(interp.alloc_oid()?);
    existing.push(DomainConstraint {
        oid,
        name,
        kind,
        refs,
        rejects_null,
        null_free_elements,
        finite,
        allowed,
        expr,
        trusted,
        validated: !c.skip_validation,
    });
    Ok(())
}

/// domainAddCheckConstraint: a domain's new CHECK constraints depend on
/// what their expressions refer to.
fn record_domain_constraint_dependencies(
    interp: &mut PgCatalog,
    typid: PgTypeOid,
) -> Result<(), DdlError> {
    let pending: Vec<(String, Vec<super::depend::Reference>)> = interp
        .domain_constraints
        .get_mut(&typid)
        .into_iter()
        .flatten()
        .filter(|c| !c.refs.is_empty())
        .map(|c| (c.name.clone(), std::mem::take(&mut c.refs)))
        .collect();
    for (name, refs) in pending {
        super::depend::record_named(
            interp,
            super::depend::NamedObject::DomainConstraint { typid, name },
            &refs,
        )?;
    }
    Ok(())
}

/// What a domain CHECK expression says (see [`check_domain_check_expression`]).
struct DomainCheck {
    /// What it refers to.
    refs: Vec<super::depend::Reference>,
    /// FALSE for a NULL `VALUE` (see [`crate::nonnull::subst`]).
    rejects_null: bool,
    /// Keeps NULL elements out of an array `VALUE` (see
    /// [`crate::nonnull::checks::null_free_arrays`]).
    null_free_elements: bool,
    /// Keeps `VALUE` finite (see [`crate::nonnull::checks::finite_column`]).
    finite: bool,
    /// The values and bounds it allows `VALUE` (see
    /// [`crate::nonnull::checks::allowed_values`]).
    allowed: Option<crate::refine::Refinement>,
    /// What its operators and functions resolved to.
    trusted: crate::nonnull::TrustedNodes,
}

/// What domain CHECK `expr` over `base_type` refers to, if it analyzes
/// (for the catalog oracle).
#[cfg(feature = "pg_sanity")]
pub(crate) fn domain_check_references(
    interp: &PgCatalog,
    base_type: PgTypeOid,
    expr: &typedpg_pg_query::ast::Node,
) -> Option<Vec<super::depend::Reference>> {
    check_domain_check_expression(interp, base_type, Some(expr))
        .ok()
        .map(|c| c.refs)
}

/// A domain CHECK expression sees `VALUE` as a value of the base type and
/// must yield boolean (`domainAddCheckConstraint`).
fn check_domain_check_expression(
    interp: &PgCatalog,
    base_type: PgTypeOid,
    expr: Option<&typedpg_pg_query::ast::Node>,
) -> Result<DomainCheck, DdlError> {
    use crate::expr::{TypeGoal, infer_expr};
    use crate::nullability::NullabilityContext;
    use crate::param_collector::ParamCollector;
    use crate::pg_catalog::oid;
    use crate::scope::Scope;

    let value = PgAttribute {
        attrelid: crate::pg_catalog::PG_CLASS_RELID,
        attname: "value".to_owned(),
        atttypid: base_type,
        attnum: 1,
        attnotnull: false,
        atthasdef: false,
        attgenerated: None,
        atttypmod: None,
        attidentity: None,
        attcollation: None,
        attislocal: true,
        attinhcount: 0,
    };
    let mut scope = Scope::default();
    scope.add_dml_target(
        interp,
        "",
        crate::qualified_name::QualifiedName::new("", ""),
        std::slice::from_ref(&value),
    );
    let null_ctx = NullabilityContext::default();
    let mut params = ParamCollector::default();
    super::expr_kind::check_expr_kind(interp, expr, super::expr_kind::ExprKind::CheckConstraint)?;
    // A domain CHECK has no parameters (transformParamRef finds no hook).
    if let Some(number) = expr
        .iter()
        .flat_map(|n| n.nodes())
        .find_map(|(n, _)| match n {
            typedpg_pg_query::NodeRef::ParamRef(p) => Some(p.number),
            _ => None,
        })
    {
        return Err(DdlError::Parse(format!("there is no parameter ${number}")));
    }
    let log = crate::nonnull::StrictLog::default();
    let (result, refs) = super::depend::collect(|| {
        infer_expr(
            expr,
            crate::expr::Ctx::new(&scope, &null_ctx, interp).logging_strictness(&log),
            &mut params,
            TypeGoal::NONE,
        )
    });
    let result = result
        .and_then(|r| {
            r.check_unknown_value_coercion(
                oid::BOOL,
                crate::coerce::CoercionContext::Assignment,
                interp,
                expr,
            )?;
            Ok(r)
        })
        .map_err(|e| DdlError::UnsupportedDdl(format!("{e} (in domain CHECK constraint)")))?;
    if !crate::coerce::coerces_to_boolean(result.type_oid, interp) {
        return Err(DdlError::UnsupportedDdl(format!(
            "argument of CHECK must be type boolean, not type {}",
            super::util::format_type_for_message(interp, result.type_oid)
        )));
    }
    let rejects_null = expr.is_some_and(|expr| {
        crate::eval::over_scope(expr, &scope, interp, |e| {
            let null = |n: &ast::Node| {
                matches!(n, ast::Node::ColumnRef(_)).then_some(crate::eval::Fact::Null)
            };
            e.is(&null, false)
        })
        .unwrap_or(false)
    });
    let null_free_elements = crate::nonnull::checks::null_free_arrays(expr, &log)
        .iter()
        .any(|c| c == "value");
    let finite = crate::nonnull::checks::finite_columns_of(expr, &log)
        .iter()
        .any(|c| c == "value");
    let collation = interp.pg_type.get(&base_type).and_then(|t| t.typcollation);
    let trusted = log.trusted();
    let allowed = crate::nonnull::checks::allowed_values(
        expr, "value", base_type, collation, interp, &trusted,
    );
    Ok(DomainCheck {
        refs,
        rejects_null,
        null_free_elements,
        finite,
        allowed,
        trusted,
    })
}

// ─── ALTER DOMAIN ───────────────────────────────────────────────────────────

/// `ALTER DOMAIN d { SET | DROP } NOT NULL | ADD constraint | DROP
/// CONSTRAINT name | { SET | DROP } DEFAULT | VALIDATE CONSTRAINT name`
/// (`AlterDomainNotNull` / `AlterDomainAddConstraint` /
/// `AlterDomainDropConstraint`, typecmds.c). NOT NULL changes flip
/// `pg_type.typnotnull`, which every column of the domain reads.
pub fn alter_domain(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::AlterDomainStmt,
) -> Result<(), DdlError> {
    let parts: Vec<&str> = stmt
        .type_name
        .iter()
        .filter_map(|n| node_string(n.as_ref()))
        .collect();
    let (schema, name) = match parts.as_slice() {
        [schema, name] => (Some(*schema), *name),
        [name] => (None, *name),
        _ => return Ok(()),
    };
    // LookupTypeName: a qualified name's schema must exist.
    if let Some(schema) = schema {
        super::util::existing_namespace(interp, schema)?;
    }
    let Some(type_oid) = interp.resolve_type_by_name(schema, name).map(|t| t.oid) else {
        return Err(DdlError::TypeNotFound(format!(
            "type \"{}\" does not exist",
            parts.join(".")
        )));
    };
    if interp.pg_type.get(&type_oid).map(|t| t.typtype) != Some(TypType::Domain) {
        return Err(DdlError::Parse(format!(
            "{} is not a domain",
            super::util::format_type_for_message(interp, type_oid)
        )));
    }
    let base_type = interp
        .pg_type
        .get(&type_oid)
        .and_then(|t| t.typbasetype)
        .unwrap_or(type_oid);
    let mut constraints = interp
        .domain_constraints
        .get(&type_oid)
        .cloned()
        .unwrap_or_default();

    match stmt.subtype {
        // SET NOT NULL / DROP NOT NULL
        AlterDomainType::AdSetNotNull => {
            let nn = typedpg_pg_query::ast::Constraint {
                contype: ConstrType::ConstrNotnull,
                ..Default::default()
            };
            add_domain_constraint(interp, name, base_type, &nn, &mut constraints)?;
        }
        AlterDomainType::AdDropNotNull => {
            constraints.retain(|c| c.kind != DomainConstraintKind::NotNull)
        }
        // ADD constraint
        AlterDomainType::AdAddConstraint => {
            if let Some(ast::Node::Constraint(c)) = stmt.def.as_ref() {
                add_domain_constraint(interp, name, base_type, c, &mut constraints)?;
            }
        }
        // DROP CONSTRAINT / VALIDATE CONSTRAINT name
        AlterDomainType::AdDropConstraint | AlterDomainType::AdValidateConstraint => {
            let before = constraints.len();
            if stmt.subtype == AlterDomainType::AdDropConstraint {
                constraints.retain(|c| c.name != stmt.name);
            }
            let found = if stmt.subtype == AlterDomainType::AdDropConstraint {
                constraints.len() != before
            } else {
                constraints.iter().any(|c| c.name == stmt.name)
            };
            if !found && !stmt.missing_ok {
                return Err(DdlError::TypeNotFound(format!(
                    "constraint \"{}\" of domain \"{}\" does not exist",
                    stmt.name,
                    parts.join("."),
                )));
            }
            // AlterDomainValidateConstraint: only a CHECK has rows to verify.
            // Both messages name the domain as written (TypeNameToString).
            if stmt.subtype == AlterDomainType::AdValidateConstraint
                && constraints
                    .iter()
                    .any(|c| c.name == stmt.name && c.kind != DomainConstraintKind::Check)
            {
                return Err(DdlError::Parse(format!(
                    "constraint \"{}\" of domain \"{}\" is not a check constraint",
                    stmt.name,
                    parts.join("."),
                )));
            }
            if stmt.subtype == AlterDomainType::AdValidateConstraint {
                for constraint in constraints.iter_mut().filter(|c| c.name == stmt.name) {
                    constraint.validated = true;
                }
            }
        }
        // SET DEFAULT: cooked like the domain's own DEFAULT
        // (AlterDomainDefault). DROP DEFAULT has no effect on typing.
        AlterDomainType::AdAlterDefault => {
            let domain_typmod = interp.pg_type.get(&type_oid).and_then(|t| t.typtypmod);
            let mut default_refs = Vec::new();
            if stmt.def.is_some() {
                let expr = &stmt.def;
                let (checked, refs) = super::depend::collect(|| {
                    super::defaults::check_default(
                        interp,
                        expr.as_ref(),
                        name,
                        base_type,
                        domain_typmod,
                    )
                });
                checked?;
                default_refs = refs;
                default_refs.extend(super::depend::literal_coercion_references(
                    interp,
                    expr.as_ref(),
                    base_type,
                ));
                // AlterDomainDefault stores no default that is a NULL
                // constant.
                if crate::ddl::defaults::is_null_default(
                    interp,
                    expr.as_ref(),
                    base_type,
                    domain_typmod,
                ) {
                    default_refs.clear();
                }
            }
            // GenerateTypeDependencies(rebuild): the domain's dependencies
            // are recorded anew — on its base type and what the new default
            // refers to.
            let addr = super::depend::ObjectAddress::type_(type_oid);
            super::depend::forget_dependencies_of(interp, addr);
            super::depend::record(
                interp,
                addr,
                std::iter::once(super::depend::ObjectAddress::type_(base_type)).chain(
                    inherited_support_functions(interp, base_type)
                        .into_iter()
                        .map(super::depend::ObjectAddress::proc),
                ),
                crate::pg_catalog::DepType::Normal,
            );
            super::depend::record_references(
                interp,
                addr,
                &default_refs,
                crate::pg_catalog::DepType::Normal,
            );
            super::depend::note_expr_type_use(
                interp,
                addr,
                super::depend::ExprTypeUse {
                    refers: super::depend::type_references(&default_refs),
                    results: Vec::new(),
                },
            );
            match &stmt.def {
                expr @ Some(_)
                    if !crate::ddl::defaults::is_null_default(
                        interp,
                        expr.as_ref(),
                        base_type,
                        domain_typmod,
                    ) =>
                {
                    interp.domain_defaults.insert(type_oid);
                    interp.domain_default_exprs.insert(
                        type_oid,
                        crate::ddl::tables::check_inherit::StoredExpr::written(expr.as_ref()),
                    );
                    let mut sequences = Vec::new();
                    crate::ddl::defaults::sequence_function_refs(
                        interp,
                        expr.as_ref(),
                        &mut sequences,
                    );
                    if sequences.is_empty() {
                        interp.domain_default_sequence_perms.remove(&type_oid);
                    } else {
                        interp
                            .domain_default_sequence_perms
                            .insert(type_oid, sequences);
                    }
                }
                _ => {
                    interp.domain_defaults.remove(&type_oid);
                    interp.domain_default_exprs.remove(&type_oid);
                    interp.domain_default_sequence_perms.remove(&type_oid);
                }
            }
        }
    }

    let typnotnull = constraints
        .iter()
        .any(|c| c.kind == DomainConstraintKind::NotNull);
    let mut changed = false;
    if let Some(t) = interp.pg_type.get_mut(&type_oid) {
        changed = t.typnotnull != typnotnull;
        t.typnotnull = typnotnull;
    }
    // A dropped constraint's dependencies go with it.
    let dropped: Vec<crate::oid::PgGenericOid> = interp
        .domain_constraints
        .get(&type_oid)
        .into_iter()
        .flatten()
        .filter(|old| constraints.iter().all(|c| c.oid != old.oid))
        .map(|old| old.oid)
        .collect();
    for oid in dropped {
        interp.remove_dependencies_of(super::depend::PG_CONSTRAINT_RELID, oid);
    }
    interp.domain_constraints.insert(type_oid, constraints);
    record_domain_constraint_dependencies(interp, type_oid)?;
    if changed {
        // Views over columns of the domain see the change too.
        let relations: Vec<PgClassOid> = interp
            .pg_attribute
            .iter()
            .filter(|(_, attrs)| attrs.iter().any(|a| a.atttypid == type_oid))
            .map(|(&relid, _)| relid)
            .collect();
        for relid in relations {
            super::views::refresh_dependent_view_nullability(interp, relid, !typnotnull);
        }
    }
    Ok(())
}

// ─── CREATE TYPE AS ENUM ────────────────────────────────────────────────────

pub fn create_enum(interp: &mut PgCatalog, stmt: &CreateEnumStmt) -> Result<(), DdlError> {
    let (nsoid, name) = ensure_qualified_name(interp, &stmt.type_name)?;
    let shell = claim_type_name(interp, nsoid, &name)?;

    let labels: Vec<String> = stmt
        .vals
        .iter()
        .filter_map(|n| node_string(n.as_ref()).map(|s| s.to_owned()))
        .collect();
    // EnumValuesCreate (PostgreSQL 19) checks each label against the
    // earlier ones.
    for (i, label) in labels.iter().enumerate() {
        check_enum_label(label)?;
        if labels[..i].contains(label) {
            return Err(DdlError::DuplicateObject(format!(
                "enum label \"{label}\" used more than once"
            )));
        }
    }

    let oid = new_type_oid(interp, shell)?;
    interp.enums_created_in_transaction.insert(oid);
    let phys = TypePhysical::ENUM;
    interp.insert_pg_type(PgType {
        oid,
        typname: name.clone(),
        typnamespace: nsoid,
        typtype: TypType::Enum,
        typcategory: TypCategory::Enum,
        typispreferred: false,
        typrelid: None,
        typelem: None,
        typarray: None,
        typbasetype: None,
        typnotnull: false,
        typtypmod: None,
        typcollation: None,
        typstorage: TypStorage::Plain,
        typlen: phys.typlen,
        typbyval: phys.typbyval,
        typalign: phys.typalign,
        typsubscript: phys.typsubscript,
        typisdefined: true,
        typdelim: ',',
    });
    for (i, label) in labels.into_iter().enumerate() {
        let enum_oid = PgEnumOid::from_nonzero(interp.alloc_oid()?);
        interp.insert_pg_enum(PgEnum {
            oid: enum_oid,
            enumtypid: oid,
            enumsortorder: (i + 1) as f32,
            enumlabel: label,
        });
    }

    register_array_type(interp, nsoid, &name, oid)?;
    let owner = super::roles::current_role(interp);
    super::acl::type_created(interp, oid, nsoid, owner);
    Ok(())
}

// ─── CREATE TYPE AS (composite) ─────────────────────────────────────────────

pub fn create_composite(interp: &mut PgCatalog, stmt: &CompositeTypeStmt) -> Result<(), DdlError> {
    let rv = stmt
        .typevar
        .as_ref()
        .ok_or_else(|| DdlError::Parse("CREATE TYPE without name".into()))?;

    let (nsoid, name) = super::util::ensure_range_var(interp, rv)?;

    // DefineCompositeType checks the type name first (for the better
    // message), then DefineRelation the relation name.
    let shell = claim_type_name(interp, nsoid, &name)?;
    // A composite type is backed by a relation (DefineCompositeType →
    // DefineRelation), which must not collide either — e.g. with a
    // sequence, which has no row type.
    super::util::check_relation_name_free(interp, nsoid, &name)?;

    // Collect column definitions before mutating, so we can resolve type
    // names against the catalog without holding a mutable borrow.
    // `(name, type, typmod, not null, collation)` per attribute.
    type FieldDef = (
        String,
        PgTypeOid,
        Option<i32>,
        bool,
        Option<crate::oid::PgCollationOid>,
    );
    let mut field_defs: Vec<FieldDef> = Vec::new();
    for col_node in &stmt.coldeflist {
        if let Some(ast::Node::ColumnDef(cd)) = col_node.as_ref()
            && let Some(tn) = cd.type_name.as_ref()
        {
            // MergeAttributes.
            if field_defs.iter().any(|f| f.0 == cd.colname) {
                return Err(DdlError::DuplicateObject(format!(
                    "column \"{}\" specified more than once",
                    cd.colname
                )));
            }
            let type_oid = super::functions::typename_type_id(interp, tn)?;
            super::tables::check_attribute_type(interp, &cd.colname, type_oid, None, false)?;
            let typmod = crate::typmod::encode(interp, type_oid, tn)?;
            let collation = super::tables::column_collation(interp, cd, type_oid)?
                .or_else(|| super::tables::type_collation(interp, type_oid));
            super::tables::check_not_setof(cd)?;
            field_defs.push((
                cd.colname.clone(),
                type_oid,
                typmod,
                cd.is_not_null,
                collation,
            ));
        }
    }

    let class_oid = PgClassOid::from_nonzero(interp.alloc_oid()?);
    let type_oid = new_type_oid(interp, shell)?;

    interp.insert_pg_class(PgClass {
        oid: class_oid,
        relname: name.clone(),
        relnamespace: nsoid,
        relkind: RelKind::CompositeType,
        reltype: Some(type_oid),
    });
    for (i, (fname, ftype, ftypmod, fnotnull, fcollation)) in field_defs.into_iter().enumerate() {
        interp.insert_pg_attribute(PgAttribute {
            attrelid: class_oid,
            attname: fname,
            atttypid: ftype,
            attnum: (i + 1) as i16,
            attnotnull: fnotnull,
            atthasdef: false,
            attgenerated: None,
            atttypmod: ftypmod,
            attidentity: None,
            attcollation: fcollation,
            attislocal: true,
            attinhcount: 0,
        });
    }
    let phys = TypePhysical::COMPOSITE;
    interp.insert_pg_type(PgType {
        oid: type_oid,
        typname: name.clone(),
        typnamespace: nsoid,
        typtype: TypType::Composite,
        typcategory: TypCategory::Composite,
        typispreferred: false,
        typrelid: Some(class_oid),
        typelem: None,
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

    register_array_type(interp, nsoid, &name, type_oid)?;

    // DefineCompositeType: the relation and its type belong to the current
    // role. The relation's relacl stays NULL (not a RELKIND the default ACLs
    // cover); the type takes the type default privileges.
    let owner = super::roles::current_role(interp);
    super::acl::relation_created_dependent(interp, class_oid, owner);
    super::acl::type_created(interp, type_oid, nsoid, owner);

    Ok(())
}

// ─── CREATE TYPE AS RANGE ───────────────────────────────────────────────────

pub fn create_range(interp: &mut PgCatalog, stmt: &CreateRangeStmt) -> Result<(), DdlError> {
    let (nsoid, name) = ensure_qualified_name(interp, &stmt.type_name)?;
    let shell = claim_type_name(interp, nsoid, &name)?;

    // DefineRange (typecmds.c): each attribute once; `subtype` is required.
    let conflicting = || DdlError::Parse("conflicting or redundant options".into());
    let qualified = |de: &typedpg_pg_query::ast::DefElem| -> Vec<String> {
        match de.arg.as_ref() {
            Some(ast::Node::TypeName(tn)) => tn
                .names
                .iter()
                .filter_map(|n| node_string(n.as_ref()))
                .map(str::to_owned)
                .collect(),
            Some(ast::Node::List(l)) => l
                .items
                .iter()
                .filter_map(|n| node_string(n.as_ref()))
                .map(str::to_owned)
                .collect(),
            Some(ast::Node::String(s)) => vec![s.sval.clone()],
            _ => Vec::new(),
        }
    };
    let mut subtype_oid: Option<PgTypeOid> = None;
    let mut subtype_opclass: Option<Vec<String>> = None;
    let mut collation_name: Option<Vec<String>> = None;
    let mut canonical_name: Option<Vec<String>> = None;
    let mut diff_name: Option<Vec<String>> = None;
    let mut multirange_names: Option<Vec<String>> = None;
    for param_node in &stmt.params {
        let Some(ast::Node::DefElem(de)) = param_node.as_ref() else {
            continue;
        };
        let slot = match de.defname.as_str() {
            "subtype" => {
                if subtype_oid.is_some() {
                    return Err(conflicting());
                }
                let Some(ast::Node::TypeName(tn)) = de.arg.as_ref() else {
                    continue;
                };
                subtype_oid = Some(super::functions::typename_type_id(interp, tn)?);
                continue;
            }
            "subtype_opclass" => &mut subtype_opclass,
            "collation" => &mut collation_name,
            "canonical" => &mut canonical_name,
            "subtype_diff" => &mut diff_name,
            "multirange_type_name" => &mut multirange_names,
            other => {
                return Err(DdlError::Parse(format!(
                    "type attribute \"{other}\" not recognized"
                )));
            }
        };
        if slot.replace(qualified(de)).is_some() {
            return Err(conflicting());
        }
    }
    let Some(subtype_oid) = subtype_oid else {
        return Err(DdlError::Parse(
            "type attribute \"subtype\" is required".into(),
        ));
    };
    if interp.pg_type.get(&subtype_oid).map(|t| t.typtype) == Some(TypType::Pseudo) {
        return Err(DdlError::Parse(format!(
            "range subtype cannot be {}",
            super::util::format_type_for_message(interp, subtype_oid)
        )));
    }
    let collatable = interp
        .pg_type
        .get(&subtype_oid)
        .is_some_and(|t| t.typcollation.is_some());
    // DefineRange: the collation given, else the subtype's.
    let mut collation = interp
        .pg_type
        .get(&subtype_oid)
        .and_then(|t| t.typcollation);
    if let Some(coll) = collation_name.as_deref() {
        if !collatable {
            return Err(DdlError::UnsupportedDdl(
                "range collation specified but subtype does not support collation".into(),
            ));
        }
        let parts: Vec<&str> = coll.iter().map(String::as_str).collect();
        collation = Some(super::collations::collation_of_parts(interp, &parts)?);
    }
    // The subtype's btree operator class: the one named, else its default.
    let subtype_opclass = match subtype_opclass.as_deref() {
        Some([schema, opclass]) => {
            super::opclass::find_opclass(interp, Some(schema), opclass, "btree").map(|c| c.oid)
        }
        Some([opclass]) => {
            super::opclass::find_opclass(interp, None, opclass, "btree").map(|c| c.oid)
        }
        Some(_) => None,
        None => super::opclass::default_opclass_id(interp, subtype_oid, "btree"),
    };
    // The support functions (findRangeCanonicalFunction /
    // findRangeSubtypeDiffFunction).
    let mut support: Vec<PgProcOid> = Vec::new();
    if let Some(canonical) = canonical_name.as_deref() {
        let Some(range_oid) = shell else {
            return Err(DdlError::Parse(
                "cannot specify a canonical function without a pre-created shell type (Create \
                 the type as a shell type, then create its canonicalization function, then do \
                 a full CREATE TYPE.)"
                    .into(),
            ));
        };
        let proc = range_support_function(interp, canonical, &[range_oid])?;
        let p = interp.pg_proc.get(&proc);
        let signature = super::functions::func_signature_string(interp, canonical, &[range_oid]);
        if p.map(|p| p.prorettype) != Some(range_oid) {
            return Err(DdlError::Parse(format!(
                "range canonical function {signature} must return range type"
            )));
        }
        if p.map(|p| p.provolatile) != Some(crate::pg_catalog::ProVolatile::Immutable) {
            return Err(DdlError::Parse(format!(
                "range canonical function {signature} must be immutable"
            )));
        }
        support.push(proc);
    }
    if let Some(diff) = diff_name.as_deref() {
        let args = [subtype_oid, subtype_oid];
        let proc = range_support_function(interp, diff, &args)?;
        let p = interp.pg_proc.get(&proc);
        let signature = super::functions::func_signature_string(interp, diff, &args);
        if p.map(|p| p.prorettype) != Some(crate::pg_catalog::oid::FLOAT8) {
            return Err(DdlError::Parse(format!(
                "range subtype diff function {signature} must return type double precision"
            )));
        }
        if p.map(|p| p.provolatile) != Some(crate::pg_catalog::ProVolatile::Immutable) {
            return Err(DdlError::Parse(format!(
                "range subtype diff function {signature} must be immutable"
            )));
        }
        support.push(proc);
    }
    let (mr_nsoid, mr_name) = match multirange_names.as_deref() {
        Some([schema, mr]) => (super::util::existing_namespace(interp, schema)?, mr.clone()),
        Some([mr]) => (nsoid, mr.clone()),
        _ => (nsoid, make_multirange_type_name(&name)),
    };
    if claim_type_name(interp, mr_nsoid, &mr_name)?.is_some() {
        return Err(DdlError::DuplicateObject(format!(
            "type \"{mr_name}\" already exists"
        )));
    }

    let oid = new_type_oid(interp, shell)?;
    let phys = TypePhysical::range(interp, subtype_oid);
    interp.insert_pg_type(PgType {
        oid,
        typname: name.clone(),
        typnamespace: nsoid,
        typtype: TypType::Range,
        typcategory: TypCategory::Range,
        typispreferred: false,
        typrelid: None,
        typelem: None,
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
    let range_array = register_array_type(interp, nsoid, &name, oid)?;

    let mr_oid = PgTypeOid::from_nonzero(interp.alloc_oid()?);
    let phys = TypePhysical::range(interp, subtype_oid);
    interp.insert_pg_type(PgType {
        oid: mr_oid,
        typname: mr_name.clone(),
        typnamespace: mr_nsoid,
        typtype: TypType::Multirange,
        typcategory: TypCategory::Range,
        typispreferred: false,
        typrelid: None,
        typelem: None,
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
    register_array_type(interp, mr_nsoid, &mr_name, mr_oid)?;
    // The multirange type is part of the range type (DefineRange:
    // DEPENDENCY_INTERNAL).
    super::depend::record(
        interp,
        super::depend::ObjectAddress::type_(mr_oid),
        [super::depend::ObjectAddress::type_(oid)],
        crate::pg_catalog::DepType::Internal,
    );
    // RangeCreate: the range type depends on its collation.
    super::depend::record(
        interp,
        super::depend::ObjectAddress::type_(oid),
        collation.map(super::depend::ObjectAddress::collation),
        crate::pg_catalog::DepType::Normal,
    );
    interp.insert_pg_range(PgRange {
        rngtypid: oid,
        rngsubtype: subtype_oid,
        rngmultitypid: Some(mr_oid),
        rngcollation: collation,
        rngsubopc: subtype_opclass,
    });

    // makeRangeConstructors / makeMultirangeConstructors: `name(sub, sub)`
    // and `name(sub, sub, text)` (not strict — NULL bounds mean infinite),
    // `mr()`, `mr(range)` and `mr(VARIADIC range[])` (strict).
    use crate::pg_catalog::oid as builtin;
    let constructors = [
        (
            &name,
            nsoid,
            vec![subtype_oid, subtype_oid],
            oid,
            false,
            false,
            "range_constructor2",
        ),
        (
            &name,
            nsoid,
            vec![subtype_oid, subtype_oid, builtin::TEXT],
            oid,
            false,
            false,
            "range_constructor3",
        ),
        (
            &mr_name,
            nsoid,
            vec![],
            mr_oid,
            true,
            false,
            "multirange_constructor0",
        ),
        (
            &mr_name,
            nsoid,
            vec![oid],
            mr_oid,
            true,
            false,
            "multirange_constructor1",
        ),
        (
            &mr_name,
            nsoid,
            vec![range_array],
            mr_oid,
            true,
            true,
            "multirange_constructor2",
        ),
    ];
    let mut range_to_multirange = None;
    for (proname, pronamespace, proargtypes, prorettype, proisstrict, variadic, prosrc) in
        constructors
    {
        let proc_oid = crate::oid::PgProcOid::from_nonzero(interp.alloc_oid()?);
        // A constructor is part of the type it builds (DEPENDENCY_INTERNAL)
        // and depends on its argument types like any function.
        let proc_addr = super::depend::ObjectAddress::proc(proc_oid);
        super::depend::record(
            interp,
            proc_addr,
            proargtypes
                .iter()
                .copied()
                .map(super::depend::ObjectAddress::type_),
            crate::pg_catalog::DepType::Normal,
        );
        super::depend::record(
            interp,
            proc_addr,
            [super::depend::ObjectAddress::type_(prorettype)],
            crate::pg_catalog::DepType::Internal,
        );
        if prorettype == mr_oid && proargtypes == [oid] {
            range_to_multirange = Some(proc_oid);
        }
        interp.insert_pg_proc(crate::pg_catalog::PgProc {
            oid: proc_oid,
            proname: proname.to_owned(),
            pronamespace,
            prokind: crate::pg_catalog::ProKind::Function,
            proallargtypes: if variadic {
                proargtypes.clone()
            } else {
                Vec::new()
            },
            proargmodes: if variadic {
                vec![crate::pg_catalog::ArgMode::Variadic]
            } else {
                Vec::new()
            },
            proargtypes,
            prorettype,
            proretset: false,
            provariadic: variadic.then_some(oid),
            proisstrict,
            pronargdefaults: 0,
            proargnames: Vec::new(),
            provolatile: crate::pg_catalog::ProVolatile::Immutable,
            proargdefaulttypes: Vec::new(),
            prolang: crate::pg_catalog::INTERNAL_LANGUAGE,
            prosupport: None,
            prosrc: Some(prosrc.to_owned()),
        });
        // `ProcedureCreate` gives the constructors the bootstrap superuser as
        // owner (`makeRangeConstructors` passes `BOOTSTRAP_SUPERUSERID`), with
        // that role's function default privileges.
        let owner = interp.roles.bootstrap;
        super::acl::function_created(interp, proc_oid, pronamespace, owner);
    }
    // makeMultirangeConstructors: the explicit cast from the range to its
    // multirange, through `mr(range)`, is part of that function
    // (CastCreate with DEPENDENCY_INTERNAL on the function and both types;
    // record_object_address_dependencies stores them newest OID first, so
    // a DROP CAST names the function as what requires it).
    if let Some(castfunc) = range_to_multirange {
        let cast_oid = PgCastOid::from_nonzero(interp.alloc_oid()?);
        interp.insert_pg_cast(PgCast {
            oid: cast_oid,
            castsource: oid,
            casttarget: mr_oid,
            castcontext: CastContext::Explicit,
            castmethod: CastMethod::Function,
            castfunc: Some(castfunc),
        });
        for owner in [
            super::depend::ObjectAddress::proc(castfunc),
            super::depend::ObjectAddress::type_(mr_oid),
            super::depend::ObjectAddress::type_(oid),
        ] {
            super::depend::record(
                interp,
                super::depend::ObjectAddress::cast(cast_oid),
                [owner],
                crate::pg_catalog::DepType::Internal,
            );
        }
    }
    super::depend::record(
        interp,
        super::depend::ObjectAddress::type_(oid),
        support.into_iter().map(super::depend::ObjectAddress::proc),
        crate::pg_catalog::DepType::Normal,
    );
    // DefineRange's TypeCreate: the range type takes the type default
    // privileges; the multirange is a dependent type.
    let owner = super::roles::current_role(interp);
    super::acl::type_created(interp, oid, nsoid, owner);
    super::acl::type_created_dependent(interp, mr_oid, owner);
    Ok(())
}

/// A range support function `names(args)` (LookupFuncName with exact
/// argument types).
fn range_support_function(
    interp: &PgCatalog,
    names: &[String],
    args: &[PgTypeOid],
) -> Result<PgProcOid, DdlError> {
    super::functions::lookup_func_name(interp, names, Some(args), true)?.ok_or_else(|| {
        DdlError::TypeNotFound(format!(
            "function {} does not exist",
            super::functions::func_signature_string(interp, names, args)
        ))
    })
}

/// PG's `makeMultirangeTypeName`: the first `range` in the range type's
/// name becomes `multirange` (`floatrange` → `floatmultirange`); a name
/// without it gets `_multirange` appended (`fr` → `fr_multirange`).
fn make_multirange_type_name(range_name: &str) -> String {
    match range_name.find("range") {
        Some(pos) => format!("{}multi{}", &range_name[..pos], &range_name[pos..]),
        None => super::util::make_object_name(range_name, "", "multirange"),
    }
}

// ─── ALTER TYPE ... ADD VALUE (enum) ────────────────────────────────────────

pub fn alter_enum(interp: &mut PgCatalog, stmt: &AlterEnumStmt) -> Result<(), DdlError> {
    // AlterEnum: typenameTypeId on the name as written — a missing schema,
    // then a missing type, named as written.
    let oid = super::util::lookup_type_name(
        &ast::TypeName {
            names: stmt.type_name.clone(),
            ..Default::default()
        },
        interp,
    )?;

    // checkEnumOwner.
    if !matches!(
        interp.pg_type.get(&oid).map(|t| t.typtype),
        Some(TypType::Enum)
    ) {
        return Err(DdlError::Parse(format!(
            "{} is not an enum",
            super::util::format_type_for_message(interp, oid)
        )));
    }

    // AddEnumLabel / RenameEnumLabel check the new label's length first.
    check_enum_label(&stmt.new_val)?;
    let not_a_label =
        |label: &str| DdlError::Parse(format!("\"{label}\" is not an existing enum label"));
    let labels = interp.pg_enum.entry(oid).or_default();

    // `RENAME VALUE old TO new` (RenameEnumLabel).
    if !stmt.old_val.is_empty() {
        if labels.iter().any(|e| e.enumlabel == stmt.new_val) {
            return Err(DdlError::DuplicateObject(format!(
                "enum label \"{}\" already exists",
                stmt.new_val
            )));
        }
        let Some(label) = labels.iter_mut().find(|e| e.enumlabel == stmt.old_val) else {
            return Err(not_a_label(&stmt.old_val));
        };
        label.enumlabel = stmt.new_val.clone();
        if interp
            .uncommitted_enum_labels
            .remove(&(oid, stmt.old_val.clone()))
        {
            interp
                .uncommitted_enum_labels
                .insert((oid, stmt.new_val.clone()));
        }
        // PG keeps the label's OID in stored expressions: they read the
        // new label.
        super::stored_exprs::rename_enum_label(interp, oid, &stmt.old_val, &stmt.new_val);
        return Ok(());
    }

    if labels.iter().any(|e| e.enumlabel == stmt.new_val) {
        if stmt.skip_if_new_val_exists {
            return Ok(());
        }
        return Err(DdlError::DuplicateObject(format!(
            "enum label \"{}\" already exists",
            stmt.new_val
        )));
    }

    // AddEnumLabel: `labels` is ordered by enumsortorder.
    let new_sortorder = if stmt.new_val_neighbor.is_empty() {
        // The end of the list: one more than the last member, or 1.
        labels.last().map_or(1.0, |e| e.enumsortorder + 1.0)
    } else {
        let Some(nbr_index) = labels
            .iter()
            .position(|e| e.enumlabel == stmt.new_val_neighbor)
        else {
            return Err(not_a_label(&stmt.new_val_neighbor));
        };
        let other_nbr_index = if stmt.new_val_is_after {
            nbr_index.checked_add(1)
        } else {
            nbr_index.checked_sub(1)
        };
        match other_nbr_index.filter(|&i| i < labels.len()) {
            None if stmt.new_val_is_after => labels[nbr_index].enumsortorder + 1.0,
            None => labels[nbr_index].enumsortorder - 1.0,
            Some(other_nbr_index) => {
                // Halfway between the neighbours, in float4: when that
                // rounds to one of them, PG renumbers the members 1..n
                // (RenumberEnumType) and computes the midpoint again.
                let midpoint = |labels: &[PgEnum]| {
                    let (a, b) = (
                        labels[nbr_index].enumsortorder,
                        labels[other_nbr_index].enumsortorder,
                    );
                    let m = (a + b) / 2.0;
                    (m != a && m != b).then_some(m)
                };
                match midpoint(labels) {
                    Some(m) => m,
                    None => {
                        for (i, e) in labels.iter_mut().enumerate() {
                            e.enumsortorder = (i + 1) as f32;
                        }
                        midpoint(labels).expect("consecutive integers have a float4 midpoint")
                    }
                }
            }
        }
    };

    // check_safe_enum_use: until the transaction commits, the new label
    // is unusable unless the type is new too.
    if !interp.enums_created_in_transaction.contains(&oid) {
        interp
            .uncommitted_enum_labels
            .insert((oid, stmt.new_val.clone()));
    }
    let enum_oid = PgEnumOid::from_nonzero(interp.alloc_oid()?);
    interp.insert_pg_enum(PgEnum {
        oid: enum_oid,
        enumtypid: oid,
        enumsortorder: new_sortorder,
        enumlabel: stmt.new_val.clone(),
    });

    Ok(())
}

// ─── DefineStmt: CREATE TYPE name / CREATE TYPE name (...) ──────────────────

/// Handle `DefineStmt` which covers shell types (`CREATE TYPE citext;`) and
/// full type definitions (`CREATE TYPE citext (INPUT = ..., OUTPUT = ...)`)
/// (DefineType): a full definition fills in a shell made beforehand.
pub fn define_type(interp: &mut PgCatalog, stmt: &DefineStmt) -> Result<(), DdlError> {
    let obj_type = stmt.kind;
    if obj_type != ObjectType::ObjectType {
        return Ok(());
    }

    let (nsoid, name) = ensure_qualified_name(interp, &stmt.defnames)?;
    let already_exists = || DdlError::DuplicateObject(format!("type \"{name}\" already exists"));
    let mut typoid = interp.type_by_qname.get(&(nsoid, name.clone())).copied();
    if let Some(oid) = typoid
        && interp.pg_type.get(&oid).is_some_and(|t| t.typisdefined)
    {
        if !move_array_type_name(interp, oid, &name, nsoid) {
            return Err(already_exists());
        }
        typoid = None;
    }
    if stmt.definition.is_empty() {
        if typoid.is_some() {
            return Err(already_exists());
        }
        create_base_type(interp, nsoid, &name)?;
        return Ok(());
    }
    let Some(oid) = typoid else {
        return Err(DdlError::DuplicateObject(format!(
            "type \"{name}\" does not exist (Create the type as a shell type, then create its \
             I/O functions, then do a full CREATE TYPE.)"
        )));
    };
    define_base_type(interp, nsoid, &name, oid, &stmt.definition)
}

/// The value of a `CREATE TYPE` option, as DefineType's `defGetString` reads
/// it (a name's last component, a string or a number), lowercased.
fn option_word(de: &typedpg_pg_query::ast::DefElem) -> Option<String> {
    match de.arg.as_ref()? {
        ast::Node::TypeName(tn) => tn
            .names
            .last()
            .and_then(|n| super::util::node_string(n.as_ref()))
            .map(str::to_ascii_lowercase),
        ast::Node::String(s) => Some(s.sval.to_ascii_lowercase()),
        ast::Node::Integer(i) => Some(i.ival.to_string()),
        _ => None,
    }
}

/// `defGetQualifiedName` of a support-function option.
fn option_names(de: &typedpg_pg_query::ast::DefElem) -> Vec<String> {
    match de.arg.as_ref() {
        Some(ast::Node::TypeName(tn)) => tn
            .names
            .iter()
            .filter_map(|n| node_string(n.as_ref()))
            .map(str::to_owned)
            .collect(),
        Some(ast::Node::List(l)) => l
            .items
            .iter()
            .filter_map(|n| node_string(n.as_ref()))
            .map(str::to_owned)
            .collect(),
        Some(ast::Node::String(s)) => vec![s.sval.clone()],
        _ => Vec::new(),
    }
}

/// One of a base type's support functions (`findTypeInputFunction` and
/// friends): `names` taking one of `signatures` (the first is the one error
/// messages show), returning `rettype`.
fn find_type_support_function(
    interp: &PgCatalog,
    what: &str,
    names: &[String],
    signatures: &[&[PgTypeOid]],
    rettype: PgTypeOid,
) -> Result<PgProcOid, DdlError> {
    let mut found = None;
    for args in signatures {
        if let Some(oid) = super::functions::lookup_func_name(interp, names, Some(args), true)? {
            if found.is_some() {
                return Err(DdlError::Parse(format!(
                    "type {what} function {} has multiple matches",
                    names.join(".")
                )));
            }
            found = Some(oid);
        }
    }
    let Some(oid) = found else {
        return Err(DdlError::TypeNotFound(format!(
            "function {} does not exist",
            super::functions::func_signature_string(interp, names, signatures[0])
        )));
    };
    if interp.pg_proc.get(&oid).map(|p| p.prorettype) != Some(rettype) {
        return Err(DdlError::Parse(format!(
            "type {what} function {} must return type {}",
            names.join("."),
            super::util::format_type_for_message(interp, rettype)
        )));
    }
    Ok(oid)
}

/// The full `CREATE TYPE name (...)` of a base type (DefineType +
/// TypeCreate): each option once; INPUT and OUTPUT are required, and every
/// support function takes and returns what its role needs; the physical
/// layout — `LIKE` first, then INTERNALLENGTH, PASSEDBYVALUE, ALIGNMENT and
/// STORAGE over it — must be consistent. The shell becomes a defined base
/// type depending on its functions, and gets its array type.
fn define_base_type(
    interp: &mut PgCatalog,
    nsoid: PgNamespaceOid,
    name: &str,
    oid: PgTypeOid,
    options: &[Option<typedpg_pg_query::ast::Node>],
) -> Result<(), DdlError> {
    let defs: Vec<&typedpg_pg_query::ast::DefElem> = options
        .iter()
        .filter_map(|o| match o.as_ref() {
            Some(ast::Node::DefElem(de)) => Some(de.as_ref()),
            _ => None,
        })
        .collect();
    const KNOWN: &[&str] = &[
        "like",
        "internallength",
        "input",
        "output",
        "receive",
        "send",
        "typmod_in",
        "typmod_out",
        "analyze",
        "analyse",
        "subscript",
        "category",
        "preferred",
        "delimiter",
        "element",
        "default",
        "passedbyvalue",
        "alignment",
        "storage",
        "collatable",
    ];
    let canonical = |n: &str| if n == "analyse" { "analyze" } else { n }.to_owned();
    let mut seen: Vec<String> = Vec::new();
    for de in &defs {
        if !KNOWN.contains(&de.defname.as_str()) {
            // Only a WARNING in PG.
            continue;
        }
        let key = canonical(&de.defname);
        if seen.contains(&key) {
            return Err(DdlError::Parse("conflicting or redundant options".into()));
        }
        seen.push(key);
    }
    let get = |n: &str| defs.iter().copied().find(|d| canonical(&d.defname) == n);

    let mut phys = TypePhysical::VARIABLE_BASE;
    let mut storage = TypStorage::Plain;
    if let Some(like) = get("like")
        && let Some(ast::Node::TypeName(tn)) = like.arg.as_ref()
    {
        let like_oid = super::functions::typename_type_id(interp, tn)?;
        if let Some(t) = interp.pg_type.get(&like_oid) {
            phys = TypePhysical {
                typlen: t.typlen,
                typbyval: t.typbyval,
                typalign: t.typalign,
                typsubscript: None,
            };
            storage = t.typstorage;
        }
    }
    if let Some(de) = get("internallength") {
        phys.typlen = match option_word(de).as_deref() {
            Some("variable") | None => -1,
            Some(n) => n.parse().unwrap_or(-1),
        };
    }
    // CATEGORY: one non-control ASCII character (a category the analyzer
    // has no name for is user-defined to it).
    let typcategory = match get("category") {
        Some(de) => {
            let raw = match de.arg.as_ref() {
                Some(ast::Node::TypeName(tn)) => tn
                    .names
                    .last()
                    .and_then(|n| node_string(n.as_ref()))
                    .unwrap_or_default()
                    .to_owned(),
                Some(ast::Node::String(s)) => s.sval.clone(),
                _ => option_word(de).unwrap_or_default(),
            };
            let c = raw.bytes().next().unwrap_or(0);
            if !(32..=126).contains(&c) {
                return Err(DdlError::Parse(format!(
                    "invalid type category \"{raw}\": must be simple ASCII"
                )));
            }
            typcategory_of(c)
        }
        None => TypCategory::UserDefined,
    };
    let typispreferred = get("preferred").is_some_and(super::operators::def_bool);
    // DELIMITER: its first byte (DefineType's `p[0]`), stored as `"char"`.
    let first_byte = |d: &str| char::from(d.as_bytes().first().copied().unwrap_or(0));
    let typdelim = match get("delimiter").and_then(|de| de.arg.as_ref()) {
        Some(ast::Node::String(d)) => first_byte(&d.sval),
        Some(ast::Node::TypeName(tn)) => first_byte(
            tn.names
                .last()
                .and_then(|n| node_string(n.as_ref()))
                .unwrap_or_default(),
        ),
        Some(ast::Node::Integer(i)) => first_byte(&i.ival.to_string()),
        _ => ',',
    };
    let mut element = None;
    if let Some(de) = get("element")
        && let Some(ast::Node::TypeName(tn)) = de.arg.as_ref()
    {
        let elem = super::functions::typename_type_id(interp, tn)?;
        if interp.pg_type.get(&elem).map(|t| t.typtype) == Some(TypType::Pseudo) {
            return Err(DdlError::Parse(format!(
                "array element type cannot be {}",
                super::util::format_type_for_message(interp, elem)
            )));
        }
        element = Some(elem);
    }
    if let Some(de) = get("passedbyvalue") {
        phys.typbyval = super::operators::def_bool(de);
    }
    if let Some(de) = get("alignment") {
        phys.typalign = match option_word(de).as_deref() {
            Some("double" | "float8") => TypAlign::Double,
            Some("int4" | "integer") => TypAlign::Int,
            Some("int2" | "smallint") => TypAlign::Short,
            Some("char" | "bpchar") => TypAlign::Char,
            other => {
                return Err(DdlError::Parse(format!(
                    "alignment \"{}\" not recognized",
                    other.unwrap_or_default()
                )));
            }
        };
    }
    if let Some(de) = get("storage") {
        storage = parse_storage(de).ok_or_else(|| {
            DdlError::Parse(format!(
                "storage \"{}\" not recognized",
                option_word(de).unwrap_or_default()
            ))
        })?;
    }
    let names_of = |n: &str| get(n).map(option_names);
    let Some(input) = names_of("input") else {
        return Err(DdlError::Parse(
            "type input function must be specified".into(),
        ));
    };
    let Some(output) = names_of("output") else {
        return Err(DdlError::Parse(
            "type output function must be specified".into(),
        ));
    };
    if get("typmod_in").is_none() && get("typmod_out").is_some() {
        return Err(DdlError::Parse(
            "type modifier output function is useless without a type modifier input function"
                .into(),
        ));
    }
    use crate::pg_catalog::oid as builtin;
    const CSTRING: PgTypeOid = PgTypeOid::from_raw(2275);
    const INTERNAL: PgTypeOid = PgTypeOid::from_raw(2281);
    const CSTRING_ARRAY: PgTypeOid = PgTypeOid::from_raw(1263);
    let mut functions = vec![
        find_type_support_function(
            interp,
            "input",
            &input,
            &[&[CSTRING], &[CSTRING, builtin::OID, builtin::INT4]],
            oid,
        )?,
        find_type_support_function(interp, "output", &output, &[&[oid]], CSTRING)?,
    ];
    if let Some(receive) = names_of("receive") {
        functions.push(find_type_support_function(
            interp,
            "receive",
            &receive,
            &[&[INTERNAL], &[INTERNAL, builtin::OID, builtin::INT4]],
            oid,
        )?);
    }
    if let Some(send) = names_of("send") {
        functions.push(find_type_support_function(
            interp,
            "send",
            &send,
            &[&[oid]],
            PgTypeOid::from_raw(17), // bytea
        )?);
    }
    if let Some(typmod_in) = names_of("typmod_in") {
        functions.push(find_type_support_function(
            interp,
            "modifier input",
            &typmod_in,
            &[&[CSTRING_ARRAY]],
            builtin::INT4,
        )?);
        interp.types_with_typmodin.insert(oid);
    }
    if let Some(typmod_out) = names_of("typmod_out") {
        functions.push(find_type_support_function(
            interp,
            "modifier output",
            &typmod_out,
            &[&[builtin::INT4]],
            CSTRING,
        )?);
    }
    if let Some(analyze) = names_of("analyze") {
        functions.push(find_type_support_function(
            interp,
            "analyze",
            &analyze,
            &[&[INTERNAL]],
            builtin::BOOL,
        )?);
    }
    let subscript = match (get("subscript"), element) {
        (Some(de), _) => subscript_handler(interp, de)?,
        // An ELEMENT without SUBSCRIPT: raw_array_subscript_handler, when
        // it can be used (DefineType's backwards compatibility).
        (None, Some(elem)) => {
            let elem_len = interp.pg_type.get(&elem).map_or(-1, |t| t.typlen);
            if phys.typlen > 0 && !phys.typbyval && elem_len > 0 {
                interp
                    .find_functions(Some("pg_catalog"), "raw_array_subscript_handler")
                    .first()
                    .map(|p| p.oid)
            } else {
                return Err(DdlError::Parse(
                    "element type cannot be specified without a subscripting function".into(),
                ));
            }
        }
        (None, None) => None,
    };
    functions.extend(subscript);
    // COLLATABLE = true: the database's default collation.
    let typcollation = get("collatable")
        .filter(|de| super::operators::def_bool(de))
        .map(|_| crate::oid::PgCollationOid::from_raw(100));

    // TypeCreate's checks of the physical layout.
    if !(phys.typlen > 0 || phys.typlen == -1 || phys.typlen == -2) {
        return Err(DdlError::Parse(format!(
            "invalid type internal size {}",
            phys.typlen
        )));
    }
    if phys.typbyval {
        let align_for = match phys.typlen {
            1 => Some(TypAlign::Char),
            2 => Some(TypAlign::Short),
            4 => Some(TypAlign::Int),
            8 => Some(TypAlign::Double),
            _ => None,
        };
        match align_for {
            None => {
                return Err(DdlError::Parse(format!(
                    "internal size {} is invalid for passed-by-value type",
                    phys.typlen
                )));
            }
            Some(a) if a != phys.typalign => {
                return Err(DdlError::Parse(format!(
                    "alignment \"{}\" is invalid for passed-by-value type of size {}",
                    char::from(phys.typalign.as_char()),
                    phys.typlen
                )));
            }
            _ => {}
        }
    } else if (phys.typlen == -1 && !matches!(phys.typalign, TypAlign::Int | TypAlign::Double))
        || (phys.typlen == -2 && phys.typalign != TypAlign::Char)
    {
        return Err(DdlError::Parse(format!(
            "alignment \"{}\" is invalid for variable-length type",
            char::from(phys.typalign.as_char())
        )));
    }
    if storage != TypStorage::Plain && phys.typlen != -1 {
        return Err(DdlError::Parse(
            "fixed-size types must have storage PLAIN".into(),
        ));
    }

    if let Some(t) = interp.pg_type.get_mut(&oid) {
        t.typtype = TypType::Base;
        t.typcategory = typcategory;
        t.typispreferred = typispreferred;
        t.typelem = element;
        t.typcollation = typcollation;
        t.typisdefined = true;
        t.typlen = phys.typlen;
        t.typbyval = phys.typbyval;
        t.typalign = phys.typalign;
        t.typstorage = storage;
        t.typsubscript = subscript;
        t.typdelim = typdelim;
    }
    // GenerateTypeDependencies: the type depends on its support functions.
    super::depend::record(
        interp,
        super::depend::ObjectAddress::type_(oid),
        functions
            .into_iter()
            .map(super::depend::ObjectAddress::proc),
        crate::pg_catalog::DepType::Normal,
    );
    let has_array = interp
        .pg_type
        .get(&oid)
        .is_some_and(|t| t.typarray.is_some());
    if !has_array {
        register_array_type(interp, nsoid, name, oid)?;
    }
    // DefineType: the array type takes the element's typmod functions, and
    // depends on them.
    if let Some(array) = interp.pg_type.get(&oid).and_then(|t| t.typarray) {
        let typmod: Vec<PgProcOid> = ["typmod_in", "typmod_out"]
            .into_iter()
            .flat_map(|role| support_functions_in_role(interp, oid, role))
            .collect();
        super::depend::record(
            interp,
            super::depend::ObjectAddress::type_(array),
            typmod.into_iter().map(super::depend::ObjectAddress::proc),
            crate::pg_catalog::DepType::Normal,
        );
    }
    // DefineType's TypeCreate: the now-defined type takes the current role as
    // owner and the type default privileges (TypeShellMake leaves the ACL
    // NULL).
    let owner = super::roles::current_role(interp);
    super::acl::type_created(interp, oid, nsoid, owner);
    Ok(())
}

/// The `pg_type.typcategory` of a CATEGORY character (an unnamed one is
/// user-defined).
fn typcategory_of(c: u8) -> TypCategory {
    match c {
        b'A' => TypCategory::Array,
        b'B' => TypCategory::Boolean,
        b'C' => TypCategory::Composite,
        b'D' => TypCategory::DateTime,
        b'E' => TypCategory::Enum,
        b'G' => TypCategory::Geometric,
        b'I' => TypCategory::Network,
        b'N' => TypCategory::Numeric,
        b'P' => TypCategory::Pseudo,
        b'R' => TypCategory::Range,
        b'S' => TypCategory::String,
        b'T' => TypCategory::Timespan,
        b'V' => TypCategory::BitString,
        b'X' => TypCategory::Unknown,
        b'Z' => TypCategory::Internal,
        _ => TypCategory::UserDefined,
    }
}

/// DefineType's `STORAGE = plain | external | extended | main`.
fn parse_storage(de: &typedpg_pg_query::ast::DefElem) -> Option<TypStorage> {
    Some(match option_word(de)?.as_str() {
        "external" => TypStorage::External,
        "extended" => TypStorage::Extended,
        "main" => TypStorage::Main,
        "plain" => TypStorage::Plain,
        _ => return None,
    })
}

/// findTypeSubscriptingFunction: `SUBSCRIPT = handler` names a function
/// taking `internal`; `none` clears it; the built-in array handlers are
/// reserved for true arrays.
fn subscript_handler(
    interp: &PgCatalog,
    de: &typedpg_pg_query::ast::DefElem,
) -> Result<Option<PgProcOid>, DdlError> {
    let names: Vec<&str> = match de.arg.as_ref() {
        Some(ast::Node::TypeName(tn)) => tn
            .names
            .iter()
            .filter_map(|n| super::util::node_string(n.as_ref()))
            .collect(),
        Some(ast::Node::String(s)) => vec![s.sval.as_str()],
        _ => return Ok(None),
    };
    let (schema, name) = match names.as_slice() {
        [n] => (None, *n),
        [s, n] => (Some(*s), *n),
        _ => return Ok(None),
    };
    if schema.is_none() && name.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    const INTERNAL: PgTypeOid = PgTypeOid::from_raw(2281);
    let Some(proc) = interp
        .find_functions(schema, name)
        .into_iter()
        .find(|p| p.proargtypes == [INTERNAL])
    else {
        return Err(DdlError::TypeNotFound(format!(
            "function {}(internal) does not exist",
            names.join(".")
        )));
    };
    if matches!(
        proc.proname.as_str(),
        "array_subscript_handler" | "raw_array_subscript_handler"
    ) && interp.namespace_name(proc.pronamespace) == Some("pg_catalog")
    {
        return Err(DdlError::Parse(format!(
            "user-defined types cannot use subscripting function {}",
            proc.proname
        )));
    }
    Ok(Some(proc.oid))
}

/// `ALTER TYPE name SET (...)` (AlterType): the type must be a (non-array)
/// base type; STORAGE is checked against its layout and, with SUBSCRIPT,
/// changes its row; the support functions must fit their roles; the other
/// CREATE TYPE attributes can't be changed.
pub fn alter_type(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::AlterTypeStmt,
) -> Result<(), DdlError> {
    let tn = TypeName {
        names: stmt.type_name.clone(),
        typemod: -1,
        ..Default::default()
    };
    let oid = super::functions::typename_type_id(interp, &tn)?;
    let Some(t) = interp.pg_type.get(&oid).cloned() else {
        return Ok(());
    };
    let mut storage = None;
    let mut subscript = None;
    // The support functions set (or removed, NONE), by role.
    let mut functions: Vec<(&'static str, Option<crate::oid::PgProcOid>)> = Vec::new();
    for opt in &stmt.options {
        let Some(ast::Node::DefElem(de)) = opt.as_ref() else {
            continue;
        };
        // An option without a value means NONE.
        let has_value = de.arg.is_some();
        match de.defname.as_str() {
            "storage" => {
                let requested = parse_storage(de).ok_or_else(|| {
                    DdlError::Parse(format!(
                        "storage \"{}\" not recognized",
                        option_word(de).unwrap_or_default()
                    ))
                })?;
                if requested != TypStorage::Plain && t.typlen != -1 {
                    return Err(DdlError::Parse(
                        "fixed-size types must have storage PLAIN".into(),
                    ));
                }
                if requested == TypStorage::Plain && t.typstorage != TypStorage::Plain {
                    return Err(DdlError::Parse(
                        "cannot change type's storage to PLAIN".into(),
                    ));
                }
                storage = Some(requested);
            }
            "receive" | "send" | "typmod_in" | "typmod_out" | "analyze" | "analyse"
                if has_value =>
            {
                use crate::pg_catalog::oid as builtin;
                const CSTRING: PgTypeOid = PgTypeOid::from_raw(2275);
                const INTERNAL: PgTypeOid = PgTypeOid::from_raw(2281);
                const CSTRING_ARRAY: PgTypeOid = PgTypeOid::from_raw(1263);
                let names = option_names(de);
                let role = support_role(&de.defname);
                let function = match de.defname.as_str() {
                    "receive" => find_type_support_function(
                        interp,
                        "receive",
                        &names,
                        &[&[INTERNAL], &[INTERNAL, builtin::OID, builtin::INT4]],
                        oid,
                    ),
                    "send" => find_type_support_function(
                        interp,
                        "send",
                        &names,
                        &[&[oid]],
                        PgTypeOid::from_raw(17), // bytea
                    ),
                    "typmod_in" => find_type_support_function(
                        interp,
                        "modifier input",
                        &names,
                        &[&[CSTRING_ARRAY]],
                        builtin::INT4,
                    ),
                    "typmod_out" => find_type_support_function(
                        interp,
                        "modifier output",
                        &names,
                        &[&[builtin::INT4]],
                        CSTRING,
                    ),
                    _ => find_type_support_function(
                        interp,
                        "analyze",
                        &names,
                        &[&[INTERNAL]],
                        builtin::BOOL,
                    ),
                }?;
                functions.push((role, Some(function)));
                if de.defname == "typmod_in" {
                    interp.types_with_typmodin.insert(oid);
                }
            }
            "typmod_in" => {
                functions.push(("typmod_in", None));
                interp.types_with_typmodin.remove(&oid);
            }
            "receive" | "send" | "typmod_out" | "analyze" | "analyse" => {
                functions.push((support_role(&de.defname), None));
            }
            "subscript" => {
                let handler = subscript_handler(interp, de)?;
                functions.push(("subscript", handler));
                subscript = Some(handler);
            }
            "internallength" | "input" | "output" | "category" | "preferred" | "default"
            | "element" | "delimiter" | "collatable" => {
                return Err(DdlError::Parse(format!(
                    "type attribute \"{}\" cannot be changed",
                    de.defname
                )));
            }
            other => {
                return Err(DdlError::Parse(format!(
                    "type attribute \"{other}\" not recognized"
                )));
            }
        }
    }
    let is_true_array = t.typelem.is_some_and(|e| {
        t.typcategory == TypCategory::Array && interp.array_type_of(e) == Some(oid)
    });
    if t.typtype != TypType::Base || is_true_array {
        return Err(DdlError::UnsupportedDdl(format!(
            "{} is not a base type",
            super::util::format_type_for_message(interp, oid)
        )));
    }
    if let Some(row) = interp.pg_type.get_mut(&oid) {
        if let Some(storage) = storage {
            row.typstorage = storage;
        }
        if let Some(subscript) = subscript {
            row.typsubscript = subscript;
        }
    }
    // AlterTypeRecurse's GenerateTypeDependencies (rebuild): the type
    // depends on its support functions as they are now — its array type on
    // the typmod ones too.
    let array = interp.pg_type.get(&oid).and_then(|t| t.typarray);
    for (role, function) in functions {
        replace_support_function(interp, oid, role, function);
        if let Some(array) = array
            && matches!(role, "typmod_in" | "typmod_out")
        {
            replace_support_function(interp, array, role, function);
        }
    }
    Ok(())
}

/// The support functions of `role` type `typ` depends on (by their
/// signature, see [`replace_support_function`]).
fn support_functions_in_role(interp: &PgCatalog, typ: PgTypeOid, role: &str) -> Vec<PgProcOid> {
    use crate::pg_catalog::{DepType, PG_PROC_RELID, PG_TYPE_RELID};
    let type_obj = crate::oid::PgGenericOid::from_nonzero(typ.into_nonzero());
    interp
        .pg_depend
        .iter()
        .filter(|d| {
            d.classid == PG_TYPE_RELID
                && d.objid == type_obj
                && d.refclassid == PG_PROC_RELID
                && d.deptype == DepType::Normal
        })
        .filter_map(|d| interp.pg_proc.get(&PgProcOid::new(d.refobjid.get())?))
        .filter(|p| support_role_fits(p, typ, role))
        .map(|p| p.oid)
        .collect()
}

/// Whether routine `p` has the signature of type `oid`'s `role` support
/// function.
fn support_role_fits(p: &crate::pg_catalog::PgProc, oid: PgTypeOid, role: &str) -> bool {
    use crate::pg_catalog::oid as builtin;
    const CSTRING: PgTypeOid = PgTypeOid::from_raw(2275);
    const INTERNAL: PgTypeOid = PgTypeOid::from_raw(2281);
    const CSTRING_ARRAY: PgTypeOid = PgTypeOid::from_raw(1263);
    const BYTEA: PgTypeOid = PgTypeOid::from_raw(17);
    match role {
        "receive" => p.prorettype == oid && p.proargtypes.first() == Some(&INTERNAL),
        "send" => p.proargtypes == [oid] && p.prorettype == BYTEA,
        "typmod_in" => p.proargtypes == [CSTRING_ARRAY] && p.prorettype == builtin::INT4,
        "typmod_out" => p.proargtypes == [builtin::INT4] && p.prorettype == CSTRING,
        "analyze" => p.proargtypes == [INTERNAL] && p.prorettype == builtin::BOOL,
        _ => p.proargtypes == [INTERNAL] && p.prorettype == INTERNAL,
    }
}

/// The support function role an ALTER TYPE option names.
fn support_role(option: &str) -> &'static str {
    match option {
        "receive" => "receive",
        "send" => "send",
        "typmod_in" => "typmod_in",
        "typmod_out" => "typmod_out",
        _ => "analyze",
    }
}

/// Replace type `oid`'s dependency on its `role` support function — the
/// one of the role's signature (findTypeReceiveFunction & co.) — with one
/// on `function`.
fn replace_support_function(
    interp: &mut PgCatalog,
    oid: PgTypeOid,
    role: &str,
    function: Option<crate::oid::PgProcOid>,
) {
    use crate::pg_catalog::{DepType, PG_PROC_RELID, PG_TYPE_RELID};
    let fits = |p: &crate::pg_catalog::PgProc| support_role_fits(p, oid, role);
    let type_obj = crate::oid::PgGenericOid::from_nonzero(oid.into_nonzero());
    let old: Vec<crate::oid::PgGenericOid> = interp
        .pg_depend
        .iter()
        .filter(|d| {
            d.classid == PG_TYPE_RELID
                && d.objid == type_obj
                && d.refclassid == PG_PROC_RELID
                && d.deptype == DepType::Normal
                && crate::oid::PgProcOid::new(d.refobjid.get())
                    .and_then(|p| interp.pg_proc.get(&p))
                    .is_some_and(fits)
        })
        .map(|d| d.refobjid)
        .collect();
    interp.pg_depend.retain(|d| {
        !(d.classid == PG_TYPE_RELID
            && d.objid == type_obj
            && d.refclassid == PG_PROC_RELID
            && d.deptype == DepType::Normal
            && old.contains(&d.refobjid))
    });
    super::depend::record(
        interp,
        super::depend::ObjectAddress::type_(oid),
        function.map(super::depend::ObjectAddress::proc),
        DepType::Normal,
    );
}

/// Register a shell type (`CREATE TYPE name;`, or the not-yet-defined result
/// type of a C function).
pub(crate) fn create_base_type(
    interp: &mut PgCatalog,
    nsoid: PgNamespaceOid,
    name: &str,
) -> Result<PgTypeOid, DdlError> {
    // TypeShellMake: a pseudo-type placeholder, not yet defined and without
    // an array type (the full CREATE TYPE adds it).
    let oid = PgTypeOid::from_nonzero(interp.alloc_oid()?);
    let phys = TypePhysical::SHELL;
    interp.insert_pg_type(PgType {
        oid,
        typname: name.to_owned(),
        typnamespace: nsoid,
        typtype: TypType::Pseudo,
        typcategory: TypCategory::Pseudo,
        typispreferred: false,
        typrelid: None,
        typelem: None,
        typarray: None,
        typbasetype: None,
        typnotnull: false,
        typtypmod: None,
        typcollation: None,
        typstorage: TypStorage::Plain,
        typlen: phys.typlen,
        typbyval: phys.typbyval,
        typalign: phys.typalign,
        typsubscript: phys.typsubscript,
        typisdefined: false,
        typdelim: ',',
    });
    // TypeShellMake: the placeholder belongs to the current role; its typacl
    // stays NULL until the full CREATE TYPE.
    let owner = super::roles::current_role(interp);
    interp.set_object_owner(super::acl::AclObject::Type(oid), owner);
    Ok(oid)
}

// ─── CREATE CAST ────────────────────────────────────────────────────────────

/// `CREATE CAST (source AS target) ...` (CreateCast, functioncmds.c, and
/// CastCreate): no pseudo-types; a cast function takes the source (or
/// something it is binary-coercible to), an optional int4 typmod and bool
/// explicit flag, and returns the target (or something binary-coercible to
/// it) — a plain, non-set function; WITHOUT FUNCTION needs physically
/// identical, binary-compatible types.
pub fn create_cast(interp: &mut PgCatalog, stmt: &CreateCastStmt) -> Result<(), DdlError> {
    let (Some(source), Some(target)) = (stmt.sourcetype.as_ref(), stmt.targettype.as_ref()) else {
        return Ok(());
    };
    let src = super::functions::typename_type_id(interp, source)?;
    let tgt = super::functions::typename_type_id(interp, target)?;
    let typtype = |oid: PgTypeOid| interp.pg_type.get(&oid).map(|t| t.typtype);
    let shown = |oid: PgTypeOid| super::util::format_type_for_message(interp, oid);
    let invalid = |msg: &str| Err(DdlError::Parse(msg.to_owned()));
    if typtype(src) == Some(TypType::Pseudo) {
        return Err(DdlError::Parse(format!(
            "source data type {} is a pseudo-type",
            shown(src)
        )));
    }
    if typtype(tgt) == Some(TypType::Pseudo) {
        return Err(DdlError::Parse(format!(
            "target data type {} is a pseudo-type",
            shown(tgt)
        )));
    }

    // Map `CREATE CAST` syntax to pg_cast.castmethod:
    // - WITH FUNCTION f(...)  → 'f' (Function)
    // - WITH INOUT            → 'i' (InOut)
    // - WITHOUT FUNCTION      → 'b' (Binary)
    let castmethod = if stmt.inout {
        CastMethod::InOut
    } else if stmt.func.is_some() {
        CastMethod::Function
    } else {
        CastMethod::Binary
    };
    let mut nargs = 0;
    let mut castfunc = None;
    if let Some(func) = stmt.func.as_ref() {
        let Some(oid) = super::functions::lookup_func_with_args(
            interp,
            ObjectType::ObjectFunction,
            func,
            false,
        )?
        else {
            return Ok(());
        };
        let Some(proc) = interp.pg_proc.get(&oid) else {
            return Ok(());
        };
        nargs = proc.proargtypes.len();
        if !(1..=3).contains(&nargs) {
            return invalid("cast function must take one to three arguments");
        }
        if !super::functions::is_binary_coercible(interp, src, proc.proargtypes[0]) {
            return invalid(
                "argument of cast function must match or be binary-coercible from source data \
                 type",
            );
        }
        if nargs > 1 && proc.proargtypes[1] != crate::pg_catalog::oid::INT4 {
            return invalid("second argument of cast function must be type integer");
        }
        if nargs > 2 && proc.proargtypes[2] != crate::pg_catalog::oid::BOOL {
            return invalid("third argument of cast function must be type boolean");
        }
        if !super::functions::is_binary_coercible(interp, proc.prorettype, tgt) {
            return invalid(
                "return data type of cast function must match or be binary-coercible to target \
                 data type",
            );
        }
        if proc.prokind != crate::pg_catalog::ProKind::Function {
            return invalid("cast function must be a normal function");
        }
        if proc.proretset {
            return invalid("cast function must not return a set");
        }
        castfunc = Some(oid);
    }
    if matches!(castmethod, CastMethod::Binary) {
        let physical = |oid: PgTypeOid| {
            interp
                .pg_type
                .get(&oid)
                .map(|t| (t.typlen, t.typbyval, t.typalign))
        };
        if physical(src) != physical(tgt) {
            return invalid("source and target data types are not physically compatible");
        }
        let kinds = [typtype(src), typtype(tgt)];
        if kinds.contains(&Some(TypType::Composite)) {
            return invalid("composite data types are not binary-compatible");
        }
        if crate::coerce::element_type(src, interp).is_some()
            || crate::coerce::element_type(tgt, interp).is_some()
        {
            return invalid("array data types are not binary-compatible");
        }
        if kinds.contains(&Some(TypType::Range)) || kinds.contains(&Some(TypType::Multirange)) {
            return invalid("range data types are not binary-compatible");
        }
        if kinds.contains(&Some(TypType::Enum)) {
            return invalid("enum data types are not binary-compatible");
        }
        if kinds.contains(&Some(TypType::Domain)) {
            return invalid("domain data types must not be marked binary-compatible");
        }
    }
    // Only a length coercion function (more than one argument) may cast a
    // type to itself.
    if src == tgt && nargs < 2 {
        return invalid("source data type and target data type are the same");
    }

    let castcontext = match stmt.context {
        CoercionContext::CoercionImplicit => CastContext::Implicit,
        CoercionContext::CoercionAssignment => CastContext::Assignment,
        _ => CastContext::Explicit,
    };
    // CastCreate.
    if interp.cast_by_pair.contains_key(&(src, tgt)) {
        return Err(DdlError::DuplicateObject(format!(
            "cast from type {} to type {} already exists",
            shown(src),
            shown(tgt)
        )));
    }
    let cast_oid = PgCastOid::from_nonzero(interp.alloc_oid()?);
    interp.insert_pg_cast(PgCast {
        oid: cast_oid,
        castsource: src,
        casttarget: tgt,
        castcontext,
        castmethod,
        castfunc,
    });
    // The cast depends on its function and both types.
    super::depend::record(
        interp,
        super::depend::ObjectAddress::cast(cast_oid),
        castfunc
            .map(super::depend::ObjectAddress::proc)
            .into_iter()
            .chain([
                super::depend::ObjectAddress::type_(src),
                super::depend::ObjectAddress::type_(tgt),
            ]),
        crate::pg_catalog::DepType::Normal,
    );
    Ok(())
}

// ─── Helpers ────────────────────────────────────────────────────────────────

/// `pg_type`'s physical columns, as PostgreSQL assigns them to each kind of
/// type it creates.
pub(crate) struct TypePhysical {
    pub typlen: i16,
    pub typbyval: bool,
    pub typalign: TypAlign,
    pub typsubscript: Option<PgProcOid>,
}

impl TypePhysical {
    /// DefineEnum: a 4-byte OID, passed by value.
    pub(crate) const ENUM: Self = Self {
        typlen: 4,
        typbyval: true,
        typalign: TypAlign::Int,
        typsubscript: None,
    };
    /// A row type (CREATE TYPE AS, a table's or view's): a varlena record.
    pub(crate) const COMPOSITE: Self = Self {
        typlen: -1,
        typbyval: false,
        typalign: TypAlign::Double,
        typsubscript: None,
    };
    /// TypeShellMake: a placeholder until the full CREATE TYPE.
    pub(crate) const SHELL: Self = Self {
        typlen: 4,
        typbyval: true,
        typalign: TypAlign::Int,
        typsubscript: None,
    };
    /// DefineType's defaults for a full base type: INTERNALLENGTH =
    /// VARIABLE, not PASSEDBYVALUE, ALIGNMENT = int4.
    pub(crate) const VARIABLE_BASE: Self = Self {
        typlen: -1,
        typbyval: false,
        typalign: TypAlign::Int,
        typsubscript: None,
    };

    /// A domain stores its values like its base type (DefineDomain), but has
    /// no subscripting handler of its own: subscripting a domain goes through
    /// its base type.
    pub(crate) fn of(interp: &PgCatalog, base: PgTypeOid) -> Self {
        interp
            .pg_type
            .get(&base)
            .map_or(Self::VARIABLE_BASE, |t| Self {
                typlen: t.typlen,
                typbyval: t.typbyval,
                typalign: t.typalign,
                typsubscript: None,
            })
    }

    /// A range or multirange over `subtype` (DefineRange).
    pub(crate) fn range(interp: &PgCatalog, subtype: PgTypeOid) -> Self {
        Self {
            typalign: Self::of(interp, subtype).typalign.of_container(),
            ..Self::VARIABLE_BASE
        }
    }

    /// The array type of `element`: a varlena whose alignment follows the
    /// element's, subscripted by `array_subscript_handler`.
    pub(crate) fn array(interp: &PgCatalog, element: PgTypeOid) -> Self {
        Self {
            typalign: Self::of(interp, element).typalign.of_container(),
            typsubscript: interp
                .find_functions(Some("pg_catalog"), "array_subscript_handler")
                .first()
                .map(|p| p.oid),
            ..Self::VARIABLE_BASE
        }
    }
}

/// Register an array type (`_name`) for a base type, and back-link the
/// element type's `typarray` to it so `array_type_of(element)` resolves.
fn register_array_type(
    interp: &mut PgCatalog,
    nsoid: PgNamespaceOid,
    base_name: &str,
    element_oid: PgTypeOid,
) -> Result<PgTypeOid, DdlError> {
    let array_oid = PgTypeOid::from_nonzero(interp.alloc_oid()?);
    let phys = TypePhysical::array(interp, element_oid);
    let typname = make_array_type_name(interp, nsoid, base_name);
    // DefineType and DefineDomain give the array their element's collation
    // (an enum's, a composite's or a range's array has none: neither has
    // its element).
    let typcollation = interp
        .pg_type
        .get(&element_oid)
        .and_then(|t| t.typcollation);
    // And their element's delimiter (`array_in` reads the element's).
    let typdelim = interp.pg_type.get(&element_oid).map_or(',', |t| t.typdelim);
    interp.insert_pg_type(PgType {
        oid: array_oid,
        typname,
        typnamespace: nsoid,
        typtype: TypType::Base,
        typcategory: TypCategory::Array,
        typispreferred: false,
        typrelid: None,
        typelem: Some(element_oid),
        typarray: None,
        typbasetype: None,
        typnotnull: false,
        typtypmod: None,
        typcollation,
        typstorage: TypStorage::Extended,
        typlen: phys.typlen,
        typbyval: phys.typbyval,
        typalign: phys.typalign,
        typsubscript: phys.typsubscript,
        typisdefined: true,
        typdelim,
    });
    if let Some(elem) = interp.pg_type.get_mut(&element_oid) {
        elem.typarray = Some(array_oid);
    }
    // An implicit array type is a dependent type: owned like the type it
    // arrays, which the same statement just created as the current role's.
    let owner = super::roles::current_role(interp);
    super::acl::type_created_dependent(interp, array_oid, owner);
    Ok(array_oid)
}

/// PG's `makeArrayTypeName` (pg_type.c): `_name` (truncated to fit an
/// identifier), with `_1`, `_2`, ... appended until no type of the schema
/// has it.
pub(crate) fn make_array_type_name(
    interp: &PgCatalog,
    nsoid: PgNamespaceOid,
    type_name: &str,
) -> String {
    let mut pass = 0;
    loop {
        let label = if pass == 0 {
            String::new()
        } else {
            pass.to_string()
        };
        let name = super::util::make_object_name("", type_name, &label);
        if !interp.type_by_qname.contains_key(&(nsoid, name.clone())) {
            return name;
        }
        pass += 1;
    }
}

/// `moveArrayTypeName` (pg_type.c): an autogenerated array type in the way
/// of a new type named `type_name` is renamed out of the way. `false` when
/// `type_oid` isn't one (a shell needs nothing and counts as moved).
fn move_array_type_name(
    interp: &mut PgCatalog,
    type_oid: PgTypeOid,
    type_name: &str,
    nsoid: PgNamespaceOid,
) -> bool {
    let Some(t) = interp.pg_type.get(&type_oid) else {
        return false;
    };
    if !t.typisdefined {
        return true;
    }
    let is_autogenerated_array = t.typelem.is_some_and(|elem| {
        t.typcategory == TypCategory::Array && interp.array_type_of(elem) == Some(type_oid)
    });
    if !is_autogenerated_array {
        return false;
    }
    let new_name = make_array_type_name(interp, nsoid, type_name);
    interp.rename_pg_type(type_oid, new_name, nsoid);
    true
}

/// The name check every CREATE of a type makes (`TypeCreate` / the
/// `moveArrayTypeName` calls of DefineEnum, DefineRange, ...): an existing
/// type of that name is an error — unless it is an autogenerated array
/// type, which is renamed away, or a shell, which the new type fills in
/// (keeping its OID, returned here).
pub(crate) fn claim_type_name(
    interp: &mut PgCatalog,
    nsoid: PgNamespaceOid,
    name: &str,
) -> Result<Option<PgTypeOid>, DdlError> {
    let Some(&existing) = interp.type_by_qname.get(&(nsoid, name.to_owned())) else {
        return Ok(None);
    };
    if !move_array_type_name(interp, existing, name, nsoid) {
        return Err(DdlError::DuplicateObject(format!(
            "type \"{name}\" already exists"
        )));
    }
    let shell = interp
        .pg_type
        .get(&existing)
        .is_some_and(|t| !t.typisdefined);
    if shell {
        interp.remove_pg_type(existing);
        return Ok(Some(existing));
    }
    Ok(None)
}

/// A new type's OID: the shell's it fills in, or a fresh one.
fn new_type_oid(interp: &mut PgCatalog, shell: Option<PgTypeOid>) -> Result<PgTypeOid, DdlError> {
    match shell {
        Some(oid) => Ok(oid),
        None => Ok(PgTypeOid::from_nonzero(interp.alloc_oid()?)),
    }
}

/// The `"x" is not a domain` check of the commands that name a DOMAIN
/// (DROP / COMMENT ON / GRANT ... ON DOMAIN, ALTER DOMAIN): `names` must
/// resolve to a domain. Other lookup failures are left to the caller.
pub(crate) fn check_is_domain(
    interp: &PgCatalog,
    names: &[Option<typedpg_pg_query::ast::Node>],
) -> Result<(), DdlError> {
    let parts: Vec<&str> = names
        .iter()
        .filter_map(|n| node_string(n.as_ref()))
        .collect();
    let (schema, name) = match parts.as_slice() {
        [n] => (None, *n),
        [s, n] => (Some(*s), *n),
        _ => return Ok(()),
    };
    if let Some(t) = interp.resolve_type_by_name(schema, name)
        && t.typtype != TypType::Domain
    {
        return Err(DdlError::UnsupportedDdl(format!(
            "\"{}\" is not a domain",
            parts.join(".")
        )));
    }
    Ok(())
}

/// An enum label is a `name`: at most NAMEDATALEN - 1 bytes
/// (`EnumValuesCreate`, `AddEnumLabel`, `RenameEnumLabel`).
fn check_enum_label(label: &str) -> Result<(), DdlError> {
    if label.len() > 63 {
        return Err(DdlError::Parse(format!(
            "invalid enum label \"{label}\" (Labels must be 63 bytes or less.)"
        )));
    }
    Ok(())
}

/// The type an `ALTER TYPE / DOMAIN name ...` names (`typenameTypeId`), and
/// the checks RenameType / AlterTypeNamespace make on it: a domain for
/// ALTER DOMAIN, not a table's row type, not an array type. `Ok(None)` for
/// a missing type with `missing_ok`.
fn alterable_type(
    interp: &PgCatalog,
    object: Option<&typedpg_pg_query::ast::Node>,
    objtype: ObjectType,
    missing_ok: bool,
) -> Result<Option<PgTypeOid>, DdlError> {
    let tn = match object {
        Some(ast::Node::TypeName(tn)) => (**tn).clone(),
        Some(ast::Node::List(list)) => TypeName {
            names: list.items.clone(),
            typemod: -1,
            ..Default::default()
        },
        _ => return Ok(None),
    };
    let oid = match super::functions::typename_type_id(interp, &tn) {
        Ok(oid) => oid,
        Err(_) if missing_ok => return Ok(None),
        Err(e) => return Err(e),
    };
    let Some(t) = interp.pg_type.get(&oid) else {
        return Ok(None);
    };
    let shown = |t: PgTypeOid| super::util::format_type_for_message(interp, t);
    if objtype == ObjectType::ObjectDomain && t.typtype != TypType::Domain {
        return Err(DdlError::UnsupportedDdl(format!(
            "{} is not a domain",
            shown(oid)
        )));
    }
    if t.typtype == TypType::Composite
        && t.typrelid
            .and_then(|r| interp.pg_class.get(&r))
            .is_some_and(|c| c.relkind != RelKind::CompositeType)
    {
        return Err(DdlError::UnsupportedDdl(format!(
            "{} is a table's row type (Use ALTER TABLE instead.)",
            shown(oid)
        )));
    }
    if let Some(elem) = t.typelem
        && t.typcategory == TypCategory::Array
        && interp.array_type_of(elem) == Some(oid)
    {
        return Err(DdlError::UnsupportedDdl(format!(
            "cannot alter array type {} (You can alter type {}, which will alter the array type \
             as well.)",
            shown(oid),
            shown(elem)
        )));
    }
    Ok(Some(oid))
}

/// `RenameTypeInternal` (pg_type.c): the new name must be free — an
/// autogenerated array type in the way moves aside — and the array type
/// follows with a name derived from the new one.
pub(crate) fn rename_type_internal(
    interp: &mut PgCatalog,
    oid: PgTypeOid,
    new_name: &str,
    nsoid: PgNamespaceOid,
) -> Result<(), DdlError> {
    if let Some(&existing) = interp.type_by_qname.get(&(nsoid, new_name.to_owned()))
        && existing != oid
    {
        let defined = interp
            .pg_type
            .get(&existing)
            .is_some_and(|t| t.typisdefined);
        if !(defined && move_array_type_name(interp, existing, new_name, nsoid)) {
            return Err(DdlError::DuplicateObject(format!(
                "type \"{new_name}\" already exists"
            )));
        }
    }
    interp.rename_pg_type(oid, new_name.to_owned(), nsoid);
    if let Some(array) = interp.pg_type.get(&oid).and_then(|t| t.typarray) {
        let array_name = make_array_type_name(interp, nsoid, new_name);
        interp.rename_pg_type(array, array_name, nsoid);
    }
    Ok(())
}

/// `ALTER TYPE / DOMAIN name RENAME TO new` (RenameType). A free-standing
/// composite type's relation is renamed with it.
pub(crate) fn rename_type(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::RenameStmt,
) -> Result<(), DdlError> {
    let objtype = stmt.rename_type;
    let Some(oid) = alterable_type(interp, stmt.object.as_ref(), objtype, stmt.missing_ok)? else {
        return Ok(());
    };
    let Some(t) = interp.pg_type.get(&oid).cloned() else {
        return Ok(());
    };
    if let Some(relid) = t.typrelid {
        super::util::check_relation_name_free(interp, t.typnamespace, &stmt.newname)?;
        interp.rename_pg_class(relid, stmt.newname.clone(), t.typnamespace);
        super::policies::rewrite_relation_refs(interp, relid, None, &stmt.newname);
    }
    super::policies::rewrite_type_refs(interp, oid, None, &stmt.newname);
    super::stored_exprs::follow_rename(
        interp,
        super::stored_exprs::Renamed::Type {
            oid,
            schema: None,
            name: &stmt.newname,
        },
    );
    rename_type_internal(interp, oid, &stmt.newname, t.typnamespace)
}

/// `ALTER TYPE / DOMAIN name SET SCHEMA s` (AlterTypeNamespace): no type of
/// that name may be in the new schema; the array type (and a composite's
/// relation) move along.
pub(crate) fn set_type_schema(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::AlterObjectSchemaStmt,
    new_schema: &str,
) -> Result<(), DdlError> {
    let objtype = stmt.object_type;
    let Some(oid) = alterable_type(interp, stmt.object.as_ref(), objtype, stmt.missing_ok)? else {
        return Ok(());
    };
    let Some(t) = interp.pg_type.get(&oid).cloned() else {
        return Ok(());
    };
    let Some(new_nsoid) = super::util::set_schema_target(interp, t.typnamespace, new_schema)?
    else {
        return Ok(());
    };
    let taken = |interp: &PgCatalog, name: &str| {
        interp
            .type_by_qname
            .contains_key(&(new_nsoid, name.to_owned()))
    };
    let already_exists = |name: &str| {
        DdlError::DuplicateObject(format!(
            "type \"{name}\" already exists in schema \"{}\"",
            interp.namespace_name(new_nsoid).unwrap_or_default()
        ))
    };
    if taken(interp, &t.typname) {
        return Err(already_exists(&t.typname));
    }
    let array = t
        .typarray
        .and_then(|a| interp.pg_type.get(&a))
        .map(|a| (a.oid, a.typname.clone()));
    if let Some((_, array_name)) = &array
        && taken(interp, array_name)
    {
        return Err(already_exists(array_name));
    }
    if let Some(relid) = t.typrelid {
        interp.rename_pg_class(relid, t.typname.clone(), new_nsoid);
        super::policies::rewrite_relation_refs(interp, relid, Some(new_schema), &t.typname);
    }
    super::stored_exprs::follow_rename(
        interp,
        super::stored_exprs::Renamed::Type {
            oid,
            schema: Some(new_schema),
            name: &t.typname,
        },
    );
    interp.rename_pg_type(oid, t.typname.clone(), new_nsoid);
    super::policies::rewrite_type_refs(interp, oid, Some(new_schema), &t.typname);
    if let Some((array_oid, array_name)) = array {
        interp.rename_pg_type(array_oid, array_name, new_nsoid);
    }
    Ok(())
}
