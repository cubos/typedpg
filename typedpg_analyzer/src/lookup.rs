//! Read-only queries and lookup helpers for [`PgCatalog`].
//!
//! Hosts the second `impl PgCatalog` block — everything that reads the
//! catalog rows and indexes without mutating them. Includes the PG §10.2
//! operator resolution algorithm, name/OID resolution along the search path,
//! and helpers like [`PgCatalog::attributes_of`] and
//! [`PgCatalog::enum_labels_of`] that consumers use instead of poking at the
//! HashMaps directly.

use crate::oid::{PgClassOid, PgExtensionOid, PgNamespaceOid, PgTypeOid};
use crate::pg_catalog::{
    CastContext, CastMethod, DepType, PG_CLASS_RELID, PG_EXTENSION_RELID, PG_TYPE_RELID,
    PgAttribute, PgCast, PgCatalog, PgClass, PgDepend, PgOperator, PgProc, PgType, TypType, oid,
};

/// Result of operator resolution: operand and result OIDs with any
/// polymorphic pseudo-types (`anyelement`, `anycompatiblearray`, …) already
/// substituted by the concrete types of the arguments.
#[derive(Debug, Clone)]
pub struct ResolvedOperator {
    pub left_type_oid: Option<PgTypeOid>,
    /// The operator's declared left operand (`oprleft`), before polymorphic
    /// resolution. For an ordering operator this is its btree opclass's
    /// input type (`opcintype`): `text` for a `varchar` key, `anyarray` for
    /// an array.
    pub declared_left_type_oid: Option<PgTypeOid>,
    pub right_type_oid: PgTypeOid,
    pub result_type_oid: PgTypeOid,
    /// The implementing function (`oprcode`).
    pub code: Option<crate::oid::PgProcOid>,
    /// The operator chosen (`pg_operator.oid`).
    pub oid: crate::oid::PgOperatorOid,
}

/// Outcome of [`PgCatalog::find_operator_detailed`]: a unique winner, no
/// viable candidate, or several candidates left tied after every tiebreak
/// (PG reports the last as `operator is not unique`, SQLSTATE 42725), or an
/// error of its own — a missing schema in `OPERATOR(s.op)`, or polymorphic
/// operands that can't be resolved (`anyelement = unknown` on both sides).
pub enum OperatorMatch {
    Found(ResolvedOperator),
    NotFound,
    Ambiguous,
    Error(crate::error::AnalyzeError),
}

const PG_CATALOG_SCHEMA: &str = "pg_catalog";

thread_local! {
    /// While a stored expression is analyzed: `pg_catalog` comes first on
    /// the search path whatever the path says (see [`catalog_first`]).
    static CATALOG_FIRST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with `pg_catalog` searched first. A bound stored expression
/// names every object outside `pg_catalog` qualified (see
/// [`crate::ddl::stored_exprs`]): its unqualified names are
/// `pg_catalog`'s, which a later path naming another schema first must not
/// capture — PG keeps them by OID.
pub(crate) fn catalog_first<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CATALOG_FIRST.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(CATALOG_FIRST.with(|c| c.replace(true)));
    f()
}

impl PgCatalog {
    // ── Namespace helpers ───────────────────────────────────────────────

    pub fn namespace_oid(&self, name: &str) -> Option<PgNamespaceOid> {
        // `pg_temp` names the session's temporary schema, which only the
        // migrations' session has.
        let temp = self.temp_namespace.filter(|_| self.in_migration);
        if name == "pg_temp" {
            return temp;
        }
        let oid = self.namespace_by_name.get(name).copied()?;
        if Some(oid) == self.temp_namespace && temp.is_none() {
            return None;
        }
        Some(oid)
    }

    pub fn namespace_name(&self, oid: PgNamespaceOid) -> Option<&str> {
        self.pg_namespace.get(&oid).map(|n| n.nspname.as_str())
    }

    /// IsSharedRelation (catalog.c), for tables: the catalogs shared by
    /// every database of the cluster and their TOAST tables (`relisshared`;
    /// their indexes aren't listed).
    pub(crate) fn is_shared_relation(&self, relid: PgClassOid) -> bool {
        const SHARED: [u32; 18] = [
            1213, // pg_tablespace
            1214, // pg_shdepend
            1260, // pg_authid
            1261, // pg_auth_members
            1262, // pg_database
            2396, // pg_shdescription
            2846, // pg_toast_2396
            2964, // pg_db_role_setting
            2966, // pg_toast_2964
            3592, // pg_shseclabel
            4060, // pg_toast_3592
            4177, // pg_toast_1262
            4183, // pg_toast_6100
            4185, // pg_toast_1213
            6000, // pg_replication_origin
            6100, // pg_subscription
            6243, // pg_parameter_acl
            6244, // pg_toast_6243
        ];
        SHARED.contains(&relid.get())
    }

    /// IsSystemClass (catalog.c): a relation with a pinned OID — below
    /// FirstUnpinnedObjectId (12000): the system catalogs, their indexes and
    /// TOAST tables — or one in a TOAST schema. Even a superuser may not
    /// alter or drop these (without allow_system_table_mods).
    pub(crate) fn is_system_class(&self, relid: PgClassOid) -> bool {
        /// FirstUnpinnedObjectId (transam.h).
        const FIRST_UNPINNED_OBJECT_ID: u32 = 12000;
        relid.get() < FIRST_UNPINNED_OBJECT_ID
            || self.pg_class.get(&relid).is_some_and(|c| {
                self.namespace_name(c.relnamespace)
                    .is_some_and(|n| n == "pg_toast" || n.starts_with("pg_toast_temp_"))
            })
    }

    /// IsCatalogNamespace / IsToastNamespace (catalog.c): relations may not
    /// be created in `pg_catalog` or a TOAST schema (heap_create).
    pub(crate) fn is_system_namespace(&self, nsoid: PgNamespaceOid) -> bool {
        self.namespace_name(nsoid).is_some_and(|n| {
            n == PG_CATALOG_SCHEMA || n == "pg_toast" || n.starts_with("pg_toast_temp_")
        })
    }

    /// OID of the `pg_catalog` schema (looked up once per call). Returns
    /// `None` only on an empty catalog.
    pub(crate) fn pg_catalog_oid(&self) -> Option<PgNamespaceOid> {
        self.namespace_oid(PG_CATALOG_SCHEMA)
    }

    /// `true` if `pg_catalog` appears explicitly on the search path.
    fn search_path_includes_pg_catalog(&self) -> bool {
        match self.pg_catalog_oid() {
            Some(oid) => self.search_path.contains(&oid),
            None => false,
        }
    }

    /// Search-path-aware schema resolution: if `schema` is `Some`, returns
    /// `[that_oid]`; otherwise returns the search path with `pg_catalog`
    /// implicitly prepended (PG §5.9.5).
    pub(crate) fn schemas_for_lookup(&self, schema: Option<&str>) -> Vec<PgNamespaceOid> {
        if let Some(name) = schema {
            let oid = self.namespace_oid(name);
            // LookupExplicitNamespace: a schema named explicitly needs
            // USAGE.
            if let Some(oid) = oid {
                crate::privileges::note_schema(oid);
            }
            return oid.into_iter().collect();
        }
        let mut out = Vec::with_capacity(self.search_path.len() + 2);
        // The temporary schema is searched first (recomputeNamespacePath),
        // unless the path lists `pg_temp` somewhere.
        if let Some(temp) = self.temp_namespace.filter(|_| self.in_migration)
            && !self.search_path.contains(&temp)
        {
            out.push(temp);
        }
        let catalog_first = CATALOG_FIRST.with(std::cell::Cell::get);
        if (catalog_first || !self.search_path_includes_pg_catalog())
            && let Some(pg_oid) = self.pg_catalog_oid()
        {
            out.push(pg_oid);
        }
        out.extend(
            self.search_path
                .iter()
                .copied()
                .filter(|ns| !catalog_first || Some(*ns) != self.pg_catalog_oid()),
        );
        out
    }

    /// [`Self::schemas_for_lookup`] for routines and operators: the
    /// temporary schema is never searched for them implicitly
    /// (FuncnameGetCandidates, OpernameGetCandidates), even when the path
    /// lists `pg_temp`, so one there is only reached by its qualified name.
    pub(crate) fn schemas_for_function_lookup(&self, schema: Option<&str>) -> Vec<PgNamespaceOid> {
        let mut out = self.schemas_for_lookup(schema);
        if schema.is_none()
            && let Some(temp) = self.temp_namespace
        {
            out.retain(|&ns| ns != temp);
        }
        out
    }

    // ── Relation / type / function lookups ──────────────────────────────

    /// Look up a relation by name, walking the search path when `schema` is
    /// `None`. Mirrors PG §5.9.5 (pg_catalog implicitly searched first).
    pub fn resolve_table(&self, schema: Option<&str>, name: &str) -> Option<&PgClass> {
        for nsoid in self.schemas_for_lookup(schema) {
            if let Some(&class_oid) = self.class_by_qname.get(&(nsoid, name.to_owned()))
                && let Some(class) = self.pg_class.get(&class_oid)
            {
                return Some(class);
            }
        }
        None
    }

    /// Iterate over `relname`s for tables/views/sequences visible in
    /// `schema` (or in the search path when `schema` is `None`). Used to
    /// produce "did you mean ..." hints for `UndefinedTable`.
    pub(crate) fn visible_relnames<'a>(
        &'a self,
        schema: Option<&'a str>,
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.schemas_for_lookup(schema)
            .into_iter()
            .flat_map(move |nsoid| {
                self.class_by_qname
                    .iter()
                    .filter(move |((ns, _), _)| *ns == nsoid)
                    .map(|((_, name), _)| name.as_str())
            })
    }

    /// Look up a type by name, walking the search path when `schema` is
    /// `None`.
    pub fn resolve_type_by_name(&self, schema: Option<&str>, name: &str) -> Option<&PgType> {
        for nsoid in self.schemas_for_lookup(schema) {
            if let Some(&type_oid) = self.type_by_qname.get(&(nsoid, name.to_owned()))
                && let Some(t) = self.pg_type.get(&type_oid)
            {
                return Some(t);
            }
        }
        None
    }

    /// Look up a type by OID.
    pub fn get_type(&self, oid: PgTypeOid) -> Option<&PgType> {
        self.pg_type.get(&oid)
    }

    /// Find the OID of the array type whose elements are `element_oid`.
    /// Resolves through `pg_type.typarray`, which PG keeps pointing at the
    /// canonical `_<name>` array; legacy types like `oidvector` /
    /// `int2vector` share `typelem` with `oid`/`int2` but are not pointed
    /// to by anyone's `typarray`, so they're correctly excluded.
    pub(crate) fn array_type_of(&self, element_oid: PgTypeOid) -> Option<PgTypeOid> {
        self.pg_type.get(&element_oid).and_then(|t| t.typarray)
    }

    /// Unwrap domains to their base type OID (capped at 32 levels to avoid
    /// pathological cycles in malformed catalogs).
    pub(crate) fn unwrap_domain(&self, oid: PgTypeOid) -> PgTypeOid {
        let mut current = oid;
        for _ in 0..32 {
            match self.pg_type.get(&current) {
                Some(t) if t.typtype == TypType::Domain => match t.typbasetype {
                    Some(base) => current = base,
                    None => break,
                },
                _ => break,
            }
        }
        current
    }

    /// Walk the domain chain looking for a `typnotnull` row. Returns the
    /// `typname` of the first domain that forbids NULLs, or `None` if no
    /// domain in the chain has the constraint. Capped at 32 hops, same as
    /// [`unwrap_domain`], to stay safe against malformed catalogs.
    pub(crate) fn domain_not_null_name(&self, oid: PgTypeOid) -> Option<&str> {
        let mut current = oid;
        for _ in 0..32 {
            let t = self.pg_type.get(&current)?;
            // A NOT NULL domain whose constraint is `NOT VALID` proves
            // nothing of values already of the type (a seed domain, with
            // no constraint row, goes by `typnotnull`).
            let not_valid_nn = self
                .domain_constraints
                .get(&current)
                .into_iter()
                .flatten()
                .any(|c| {
                    c.kind == crate::ddl::types::DomainConstraintKind::NotNull && !c.validated
                });
            if t.typtype == TypType::Domain && t.typnotnull && !not_valid_nn {
                return Some(&t.typname);
            }
            if t.typtype == TypType::Domain {
                current = t.typbasetype?;
            } else {
                break;
            }
        }
        None
    }

    /// The domains of `oid`'s chain, outermost first (empty for a type that
    /// isn't one).
    pub(crate) fn domain_chain(&self, oid: PgTypeOid) -> Vec<PgTypeOid> {
        let mut out = Vec::new();
        let mut current = oid;
        for _ in 0..32 {
            match self.pg_type.get(&current) {
                Some(t) if t.typtype == TypType::Domain => {
                    out.push(current);
                    match t.typbasetype {
                        Some(base) => current = base,
                        None => break,
                    }
                }
                _ => break,
            }
        }
        out
    }

    /// Whether a column of type `oid` without a DEFAULT of its own takes
    /// one from its domain (or a domain under it).
    pub(crate) fn domain_has_default(&self, oid: PgTypeOid) -> bool {
        self.domain_chain(oid)
            .iter()
            .any(|d| self.domain_defaults.contains(d))
    }

    /// Whether a domain of `oid`'s chain has a CHECK constraint, which a
    /// value coerced to it may fail.
    pub(crate) fn domain_has_checks(&self, oid: PgTypeOid) -> bool {
        self.domain_chain(oid).iter().any(|d| {
            self.domain_constraints.get(d).is_some_and(|cs| {
                cs.iter()
                    .any(|c| c.kind == crate::ddl::types::DomainConstraintKind::Check)
            })
        })
    }

    /// The error coercing a NULL to type `oid` raises: a domain of its
    /// chain is NOT NULL, or has a CHECK a NULL fails. The NOT NULL is
    /// checked first, then the CHECKs from the base domain out, by name
    /// within one (`load_domaintype_info`); the message names `oid`
    /// itself (`format_type_be` of the coercion's result type).
    pub(crate) fn domain_null_violation(&self, oid: PgTypeOid) -> Option<String> {
        self.domain_null_violation_with(oid, crate::ddl::util::format_type_for_message)
    }

    /// [`Self::domain_null_violation`] raised by a statement's execution,
    /// which names the domain under the `search_path` it runs with
    /// ([`crate::ddl::util::format_type_at_execution`]).
    pub(crate) fn domain_null_violation_at_execution(&self, oid: PgTypeOid) -> Option<String> {
        self.domain_null_violation_with(oid, crate::ddl::util::format_type_at_execution)
    }

    /// The error a statement's execution raises coercing the non-NULL
    /// constant `v` to type `oid`: a CHECK of a domain of its chain is
    /// surely FALSE for it (ExecEvalConstraintCheck). The CHECKs run from
    /// the base domain out, by name within one (`load_domaintype_info`);
    /// the first one surely FALSE is reported (one before it the analyzer
    /// can't decide may fail first, with its own message — an error all
    /// the same). The message names `oid` as the statement's `search_path`
    /// shows it. None when the base type's input may reject `v` first (an
    /// integer out of its range) or a type modifier may change it.
    pub(crate) fn domain_value_violation_at_execution(
        &self,
        oid: PgTypeOid,
        v: &crate::nonnull::Literal,
    ) -> Option<String> {
        self.domain_value_violation_with(oid, v, crate::ddl::util::format_type_at_execution)
    }

    /// [`Self::domain_value_violation_at_execution`] raised while the
    /// statement is parsed: `domain_in`, called by `array_in` for each
    /// element of an array literal of a domain (and by `record_in` for a
    /// field), checks the domain's constraints on the spot.
    pub(crate) fn domain_value_violation(
        &self,
        oid: PgTypeOid,
        v: &crate::nonnull::Literal,
    ) -> Option<String> {
        self.domain_value_violation_with(oid, v, crate::ddl::util::format_type_for_message)
    }

    fn domain_value_violation_with(
        &self,
        oid: PgTypeOid,
        v: &crate::nonnull::Literal,
        format: fn(&PgCatalog, PgTypeOid) -> String,
    ) -> Option<String> {
        use crate::nonnull::LitKind;
        use crate::pg_catalog::oid;
        let chain = self.domain_chain(oid);
        if chain.is_empty() || self.effective_typmod(oid, None).is_some() {
            return None;
        }
        let base = self.unwrap_domain(oid);
        if [oid::INT2, oid::INT4, oid::INT8].contains(&base) {
            let i = match v.kind {
                LitKind::Integer => v.text.parse::<i128>().ok()?,
                LitKind::String => crate::eval::read_integer(&v.text)?,
                _ => return None,
            };
            let fits = match base {
                oid::INT2 => i16::try_from(i).is_ok(),
                oid::INT4 => i32::try_from(i).is_ok(),
                _ => i64::try_from(i).is_ok(),
            };
            if !fits {
                return None;
            }
        }
        for d in chain.iter().rev() {
            let t = self.pg_type.get(d)?;
            let value_type = t.typbasetype?;
            let mut checks: Vec<&crate::ddl::types::DomainConstraint> = self
                .domain_constraints
                .get(d)
                .into_iter()
                .flatten()
                .filter(|c| c.kind == crate::ddl::types::DomainConstraintKind::Check)
                .collect();
            checks.sort_by(|a, b| a.name.cmp(&b.name));
            for c in checks {
                let (
                    Some(crate::ddl::tables::check_inherit::StoredExpr::Written(expr)),
                    Some(trust),
                ) = (&c.expr, &c.trusted)
                else {
                    continue;
                };
                if crate::nonnull::checks::RelationChecks::domain_check_surely_false(
                    self,
                    value_type,
                    t.typcollation,
                    (**expr).as_ref(),
                    trust,
                    v,
                ) {
                    return Some(format!(
                        "value for domain {} violates check constraint \"{}\"",
                        format(self, oid),
                        c.name
                    ));
                }
            }
        }
        None
    }

    fn domain_null_violation_with(
        &self,
        oid: PgTypeOid,
        format: fn(&PgCatalog, PgTypeOid) -> String,
    ) -> Option<String> {
        let chain = self.domain_chain(oid);
        let target = || format(self, oid);
        if chain
            .iter()
            .any(|d| self.pg_type.get(d).is_some_and(|t| t.typnotnull))
        {
            return Some(format!("domain {} does not allow null values", target()));
        }
        for d in chain.iter().rev() {
            let mut checks: Vec<&crate::ddl::types::DomainConstraint> = self
                .domain_constraints
                .get(d)
                .into_iter()
                .flatten()
                .filter(|c| c.kind == crate::ddl::types::DomainConstraintKind::Check)
                .collect();
            checks.sort_by(|a, b| a.name.cmp(&b.name));
            if let Some(c) = checks.into_iter().find(|c| c.rejects_null) {
                return Some(format!(
                    "value for domain {} violates check constraint \"{}\"",
                    target(),
                    c.name
                ));
            }
        }
        None
    }

    /// Whether no value of type `oid` holds a NULL element: a domain of its
    /// chain has a validated CHECK keeping them out. Every value of a
    /// domain type passed its validated CHECKs or is NULL; a `NOT VALID`
    /// one never checked values already of the type.
    pub(crate) fn domain_null_free_elements(&self, oid: PgTypeOid) -> bool {
        self.domain_check_says(oid, |c| c.null_free_elements)
    }

    /// The refinement every value of type `oid` has: a domain of its chain
    /// has a validated CHECK keeping it finite (see
    /// [`Self::domain_null_free_elements`]; a `NOT VALID` CHECK is left
    /// out, so a value being coerced to the domain gets no refinement
    /// from it either — less precise, never wrong).
    pub(crate) fn domain_refinement(&self, oid: PgTypeOid) -> crate::refine::Refinement {
        let mut allowed = crate::refine::Refinement::NONE;
        for d in self.domain_chain(oid) {
            // Under a nondeterministic collation, `VALUE IN ('a')` lets
            // `'A'` through.
            let collation = self.pg_type.get(&d).and_then(|t| t.typcollation);
            if crate::refine::Exact::of(d, collation, self).is_none()
                && crate::refine_bounds::OrdKind::of(d, self).is_none()
            {
                continue;
            }
            for a in self
                .domain_constraints
                .get(&d)
                .into_iter()
                .flatten()
                .filter(|c| c.validated)
                .filter_map(|c| c.allowed.as_ref())
            {
                allowed = allowed.and(a);
            }
        }
        crate::refine::Refinement {
            // (Bounds away from a date's infinities make it finite too.)
            finite: allowed.finite || self.domain_check_says(oid, |c| c.finite),
            ..allowed
        }
    }

    /// Whether a validated CHECK of a domain of `oid`'s chain says `what`.
    fn domain_check_says(
        &self,
        oid: PgTypeOid,
        what: impl Fn(&crate::ddl::types::DomainConstraint) -> bool,
    ) -> bool {
        !self.domain_constraints.is_empty()
            && self.domain_chain(oid).iter().any(|d| {
                self.domain_constraints
                    .get(d)
                    .is_some_and(|cs| cs.iter().filter(|c| c.validated).any(&what))
            })
    }

    /// True when the type chain forces non-nullable semantics on the column,
    /// independent of `pg_attribute.attnotnull`.
    pub(crate) fn type_is_not_null(&self, oid: PgTypeOid) -> bool {
        self.domain_not_null_name(oid).is_some()
    }

    /// Resolve the modifier that should apply to a column, given its
    /// `pg_attribute.atttypmod` and the column's type. PG semantics:
    /// `atttypmod` wins when present; otherwise we walk the domain chain
    /// looking for a `typtypmod` to inherit. This way `CREATE DOMAIN d AS
    /// varchar(20); CREATE TABLE t (x d)` produces a column with the right
    /// length even though `parse_column_def` left `atttypmod = None`.
    pub(crate) fn effective_typmod(&self, oid: PgTypeOid, atttypmod: Option<i32>) -> Option<i32> {
        if atttypmod.is_some() {
            return atttypmod;
        }
        let mut current = oid;
        for _ in 0..32 {
            let t = self.pg_type.get(&current)?;
            if let Some(v) = t.typtypmod {
                return Some(v);
            }
            if t.typtype == TypType::Domain {
                current = t.typbasetype?;
            } else {
                break;
            }
        }
        None
    }

    /// Subtype of a range type (`pg_range.rngsubtype`): `tstzrange` →
    /// `timestamptz`. `None` when `oid` is not a range type.
    pub(crate) fn range_subtype(&self, range_oid: PgTypeOid) -> Option<PgTypeOid> {
        self.pg_range.get(&range_oid).map(|r| r.rngsubtype)
    }

    /// The multirange type built over a range type
    /// (`pg_range.rngmultitypid`): `tstzrange` → `tstzmultirange`. `None`
    /// for non-range types and for user-defined ranges created by the DDL
    /// interpreter (which doesn't build companion multiranges yet).
    pub(crate) fn multirange_of_range(&self, range_oid: PgTypeOid) -> Option<PgTypeOid> {
        self.pg_range.get(&range_oid).and_then(|r| r.rngmultitypid)
    }

    /// The range type a multirange is built over (reverse of
    /// [`Self::multirange_of_range`]; linear scan — `pg_range` has a few
    /// dozen rows).
    pub(crate) fn range_of_multirange(&self, multirange_oid: PgTypeOid) -> Option<PgTypeOid> {
        self.pg_range
            .values()
            .find(|r| r.rngmultitypid == Some(multirange_oid))
            .map(|r| r.rngtypid)
    }

    /// Check if an implicit cast exists from `source` to `target`.
    pub fn has_implicit_cast(&self, source: PgTypeOid, target: PgTypeOid) -> bool {
        if source == target {
            return true;
        }
        match self.cast_by_pair.get(&(source, target)) {
            Some(&oid) => matches!(
                self.pg_cast.get(&oid),
                Some(PgCast {
                    castcontext: CastContext::Implicit,
                    ..
                })
            ),
            None => false,
        }
    }

    /// Check if `source` is binary-coercible to `target` — the PG rule that
    /// lets `ALTER COLUMN TYPE` skip a table rewrite.
    ///
    /// True when:
    /// - `source == target`
    /// - `source` is a domain whose base type is `target` (one level)
    /// - `pg_cast` has an implicit, binary-method entry from `source` to `target`
    pub fn is_binary_coercible(&self, source: PgTypeOid, target: PgTypeOid) -> bool {
        if source == target {
            return true;
        }
        if let Some(t) = self.pg_type.get(&source)
            && t.typtype == TypType::Domain
            && t.typbasetype == Some(target)
        {
            return true;
        }
        match self.cast_by_pair.get(&(source, target)) {
            Some(&oid) => matches!(
                self.pg_cast.get(&oid),
                Some(PgCast {
                    castcontext: CastContext::Implicit,
                    castmethod: CastMethod::Binary,
                    ..
                })
            ),
            None => false,
        }
    }

    /// Iterate over function names visible from `schema` (or the full
    /// search path when `schema` is `None`). Used for `did you mean` hints
    /// on `UndefinedFunction`.
    /// Iterate over type names visible from `schema` (or the search path
    /// when `schema` is `None`). Used for `did you mean` hints on
    /// `UndefinedType`.
    pub(crate) fn visible_type_names<'a>(
        &'a self,
        schema: Option<&'a str>,
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.schemas_for_lookup(schema)
            .into_iter()
            .flat_map(move |nsoid| {
                self.type_by_qname
                    .iter()
                    .filter(move |((ns, _), _)| *ns == nsoid)
                    .map(|((_, name), _)| name.as_str())
            })
    }

    pub(crate) fn visible_function_names<'a>(
        &'a self,
        schema: Option<&'a str>,
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.schemas_for_function_lookup(schema)
            .into_iter()
            .flat_map(move |nsoid| {
                self.proc_by_qname
                    .iter()
                    .filter(move |((ns, _), _)| *ns == nsoid)
                    .map(|((_, name), _)| name.as_str())
            })
    }

    /// Find all functions matching a name, walking the search path when
    /// `schema` is `None`.
    ///
    /// When `schema` is `Some`, only overloads in that schema are returned.
    /// When `None`, overloads from every schema on the search_path (plus
    /// `pg_catalog` if not explicitly listed) are concatenated.
    pub fn find_functions(&self, schema: Option<&str>, name: &str) -> Vec<&PgProc> {
        let mut out = Vec::new();
        for nsoid in self.schemas_for_function_lookup(schema) {
            if let Some(oids) = self.proc_by_qname.get(&(nsoid, name.to_owned())) {
                for &oid in oids {
                    if let Some(p) = self.pg_proc.get(&oid) {
                        out.push(p);
                    }
                }
            }
        }
        out
    }

    /// Find an operator matching name and operand types (see
    /// [`Self::find_operator_detailed`]); `None` for every failure.
    pub fn find_operator(
        &self,
        name: &str,
        left_oid: Option<PgTypeOid>,
        right_oid: PgTypeOid,
    ) -> Option<ResolvedOperator> {
        match self.find_operator_detailed(name, left_oid, right_oid) {
            OperatorMatch::Found(op) => Some(op),
            _ => None,
        }
    }

    /// PG's operator resolution (`oper` / `left_oper` + `make_op`,
    /// parse_oper.c): an exact match first — for `T op unknown` also
    /// `T op T`, then the domain's base type — else the candidates the
    /// operands implicitly coerce to, narrowed by the same heuristics as
    /// functions ([`crate::functions::func_select_candidate`]). The winner's
    /// polymorphic operands are then resolved
    /// (`enforce_generic_type_consistency`), which may fail on its own.
    ///
    /// `name` may be schema-qualified (`pg_catalog.+`, from `OPERATOR(…)`
    /// syntax — operator names never contain a dot); `left_oid = None` is
    /// a prefix operator. Distinguishes "no candidate at all" from "several
    /// candidates survived every tiebreak" — PG reports the latter as
    /// `operator is not unique: …` (SQLSTATE 42725).
    pub(crate) fn find_operator_detailed(
        &self,
        name: &str,
        left_oid: Option<PgTypeOid>,
        right_oid: PgTypeOid,
    ) -> OperatorMatch {
        let (schema, opname) = match name.rsplit_once('.') {
            Some((s, o)) => (Some(s), o),
            None => (None, name),
        };
        if let Some(s) = schema
            && self.namespace_oid(s).is_none()
        {
            return OperatorMatch::Error(
                crate::pgmsg::schema_does_not_exist(s, None).finalize_implicit(),
            );
        }
        let candidates = self.operator_candidates(schema, opname, left_oid.is_none());
        if candidates.is_empty() {
            return OperatorMatch::NotFound;
        }
        let args_of = |o: &PgOperator| -> Vec<PgTypeOid> {
            o.oprleft.into_iter().chain([o.oprright]).collect()
        };
        let actuals: Vec<PgTypeOid> = left_oid.into_iter().chain([right_oid]).collect();

        let exact = |l: Option<PgTypeOid>, r: PgTypeOid| {
            candidates
                .iter()
                .copied()
                .find(|o| o.oprleft == l && o.oprright == r)
        };
        let chosen = match left_oid {
            // `binary_oper_exact`: an unknown side is assumed to be the
            // other side's type; failing that, its base type.
            Some(l) => {
                let (el, er, was_unknown) = match (l, right_oid) {
                    (oid::UNKNOWN, r) => (r, r, true),
                    (l, oid::UNKNOWN) => (l, l, true),
                    (l, r) => (l, r, false),
                };
                exact(Some(el), er).or_else(|| {
                    let b = self.unwrap_domain(el);
                    (was_unknown && b != el)
                        .then(|| exact(Some(b), b))
                        .flatten()
                })
            }
            None => exact(None, right_oid),
        };
        let chosen = match chosen {
            Some(op) => op,
            None => {
                // `oper_select_candidate`.
                let arg_lists: Vec<Vec<PgTypeOid>> =
                    candidates.iter().map(|o| args_of(o)).collect();
                let arg_refs: Vec<&[PgTypeOid]> = arg_lists.iter().map(Vec::as_slice).collect();
                let matching = crate::functions::func_match_argtypes(&actuals, &arg_refs, self);
                match matching.as_slice() {
                    [] => return OperatorMatch::NotFound,
                    [one] => candidates[*one],
                    _ => {
                        let narrowed: Vec<&[PgTypeOid]> =
                            matching.iter().map(|&i| arg_refs[i]).collect();
                        match crate::functions::func_select_candidate(&actuals, &narrowed, self) {
                            Some(j) => candidates[matching[j]],
                            None => return OperatorMatch::Ambiguous,
                        }
                    }
                }
            }
        };

        // `make_op`: a shell operator (made by a COMMUTATOR / NEGATOR
        // reference) has no implementation yet.
        let mut declared = args_of(chosen);
        let (Some(result), Some(_)) = (chosen.oprresult, chosen.oprcode) else {
            let shown = |t: PgTypeOid| crate::ddl::util::format_type_for_message(self, t);
            return OperatorMatch::Error(
                crate::pgmsg::operator_is_only_a_shell(
                    chosen.oprleft.map(shown).as_deref(),
                    opname,
                    &shown(chosen.oprright),
                )
                .finalize_implicit(),
            );
        };
        match crate::polymorphic::enforce_generic_type_consistency(
            &actuals,
            &mut declared,
            result,
            false,
            self,
        ) {
            Ok((result_type_oid, _)) => {
                crate::ddl::depend::note(crate::ddl::depend::ObjectAddress::operator(chosen.oid));
                // ExecInitFunc runs the operator's function: EXECUTE. A call
                // site that records the call itself (see
                // `privileges::resolve_operator_quietly`) skips this, for a
                // STRICT call over a NULL operand never reaches ExecInitFunc.
                if let Some(code) = chosen.oprcode
                    && !crate::privileges::quiet_operator()
                {
                    crate::privileges::note_routine(code, crate::privileges::RoutineKind::Function);
                }
                OperatorMatch::Found(ResolvedOperator {
                    left_type_oid: chosen.oprleft.map(|_| declared[0]),
                    declared_left_type_oid: chosen.oprleft,
                    right_type_oid: *declared.last().unwrap_or(&chosen.oprright),
                    result_type_oid,
                    code: chosen.oprcode,
                    oid: chosen.oid,
                })
            }
            Err(e) => OperatorMatch::Error(e),
        }
    }

    /// PG's `OpernameGetCandidates`: the operators named `name` of the
    /// requested kind (prefix or binary) in `schema`, or along the search
    /// path (plus `pg_catalog` when not listed explicitly). An operator
    /// whose operand types repeat one from a schema earlier on the path is
    /// hidden by it. Shell operators (implementation not linked yet) are
    /// candidates too; choosing one is an error (`make_op`).
    fn operator_candidates(
        &self,
        schema: Option<&str>,
        name: &str,
        prefix: bool,
    ) -> Vec<&PgOperator> {
        let mut out: Vec<&PgOperator> = Vec::new();
        for nsoid in self.schemas_for_function_lookup(schema) {
            let Some(oids) = self.operator_by_qname.get(&(nsoid, name.to_owned())) else {
                continue;
            };
            let first_of_schema = out.len();
            for &oid in oids {
                if let Some(op) = self.pg_operator.get(&oid)
                    && op.oprleft.is_none() == prefix
                    && !out[..first_of_schema]
                        .iter()
                        .any(|p| p.oprleft == op.oprleft && p.oprright == op.oprright)
                {
                    out.push(op);
                }
            }
        }
        out
    }

    // ── Relationship helpers ────────────────────────────────────────────

    /// All attributes of a relation (table/view/composite type), ordered by
    /// `attnum`. Returns an empty slice when the relation has none (or when
    /// `relid` is unknown — callers usually verify the relation first).
    pub fn attributes_of(&self, relid: PgClassOid) -> &[PgAttribute] {
        self.pg_attribute
            .get(&relid)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Find one attribute of a relation by name. Linear scan over the
    /// relation's attributes (typically a handful).
    pub(crate) fn attribute_by_name(&self, relid: PgClassOid, name: &str) -> Option<&PgAttribute> {
        self.attributes_of(relid).iter().find(|a| a.attname == name)
    }

    /// Record that relation `relid`'s definition changed after the seed: a
    /// view whose query was replaced, or a relation some `ALTER` renames.
    /// A seeded system relation among them no longer carries the guarantees
    /// its seeded definition had.
    pub(crate) fn mark_relation_modified(&mut self, relid: PgClassOid) {
        self.modified_relations.insert(relid);
    }

    /// Whether [`Self::mark_relation_modified`] recorded `relid`.
    pub(crate) fn relation_was_modified(&self, relid: PgClassOid) -> bool {
        self.modified_relations.contains(&relid)
    }

    /// Enum labels of a type, ordered by `enumsortorder`.
    pub fn enum_labels_of(&self, typid: PgTypeOid) -> Vec<&str> {
        self.pg_enum
            .get(&typid)
            .map(|v| v.iter().map(|e| e.enumlabel.as_str()).collect())
            .unwrap_or_default()
    }

    /// Composite type fields (the `pg_attribute` rows of the type's
    /// `pg_class` row, found via `typrelid`).
    pub fn composite_fields_of(&self, typid: PgTypeOid) -> &[PgAttribute] {
        let Some(t) = self.pg_type.get(&typid) else {
            return &[];
        };
        let Some(relid) = t.typrelid else {
            return &[];
        };
        self.attributes_of(relid)
    }

    /// All `pg_class` rows a view depends on (deptype=Normal, classid=
    /// PG_CLASS_RELID). Yields `(refobjid, refobjsubid)` — `refobjsubid` is
    /// the column attnum, or 0 if the view depends on the whole relation.
    pub fn view_dependencies(
        &self,
        view_oid: PgClassOid,
    ) -> impl Iterator<Item = (PgClassOid, i16)> + '_ {
        self.pg_depend
            .iter()
            .filter(move |d| {
                d.classid == PG_CLASS_RELID
                    && d.objid.get() == view_oid.get()
                    && d.refclassid == PG_CLASS_RELID
                    && matches!(d.deptype, DepType::Normal)
            })
            .map(|d| {
                (
                    PgClassOid::from_nonzero(d.refobjid.into_nonzero()),
                    d.refobjsubid,
                )
            })
    }

    /// All catalog objects an extension created (deptype=Extension,
    /// refclassid=PG_EXTENSION_RELID). Yields `(classid, objid)`.
    pub(crate) fn extension_objects(
        &self,
        ext_oid: PgExtensionOid,
    ) -> impl Iterator<Item = (PgClassOid, crate::oid::PgGenericOid)> + '_ {
        self.pg_depend.iter().filter_map(move |d| {
            (d.refclassid == PG_EXTENSION_RELID
                && d.refobjid.get() == ext_oid.get()
                && matches!(d.deptype, DepType::Extension))
            .then_some((d.classid, d.objid))
        })
    }

    /// Name of the extension that owns this type, if any. Looks for a
    /// `pg_depend` row with `deptype=Extension`, `classid=PG_TYPE_RELID`,
    /// `objid=type_oid`, and resolves `refobjid` to the extension's `extname`.
    pub fn extension_of_type(&self, type_oid: PgTypeOid) -> Option<&str> {
        for d in &self.pg_depend {
            if matches!(d.deptype, DepType::Extension)
                && d.classid == PG_TYPE_RELID
                && d.objid.get() == type_oid.get()
                && d.refclassid == PG_EXTENSION_RELID
                && let Some(ext_oid) = crate::oid::PgExtensionOid::new(d.refobjid.get())
                && let Some(ext) = self.pg_extension.get(&ext_oid)
            {
                return Some(ext.extname.as_str());
            }
        }
        None
    }

    /// The extension function `proc_oid` is a member of, if any.
    pub(crate) fn extension_of_proc(&self, proc_oid: crate::oid::PgProcOid) -> Option<&str> {
        self.pg_depend.iter().find_map(|d| {
            (matches!(d.deptype, DepType::Extension)
                && d.classid == crate::pg_catalog::PG_PROC_RELID
                && d.objid.get() == proc_oid.get()
                && d.refclassid == PG_EXTENSION_RELID)
                .then(|| crate::oid::PgExtensionOid::new(d.refobjid.get()))
                .flatten()
                .and_then(|oid| self.pg_extension.get(&oid))
                .map(|e| e.extname.as_str())
        })
    }

    /// Iterate all `pg_depend` rows in the catalog. Reserved for the
    /// CASCADE walker in `ddl/drop.rs`.
    pub(crate) fn iter_pg_depend(&self) -> impl Iterator<Item = &PgDepend> + '_ {
        self.pg_depend.iter()
    }

    // ── Internal-feature accessors (tests + internal feature) ───────────

    /// `pg_range`, by the range type.
    #[cfg(any(test, feature = "internal"))]
    pub fn pg_range(&self) -> &std::collections::HashMap<PgTypeOid, crate::pg_catalog::PgRange> {
        &self.pg_range
    }

    #[cfg(any(test, feature = "internal"))]
    pub fn pg_type(&self) -> &std::collections::HashMap<PgTypeOid, PgType> {
        &self.pg_type
    }

    #[cfg(any(test, feature = "internal"))]
    pub fn pg_class(&self) -> &std::collections::HashMap<PgClassOid, PgClass> {
        &self.pg_class
    }

    #[cfg(any(test, feature = "internal"))]
    pub fn pg_inherits(&self) -> &[crate::pg_catalog::PgInherits] {
        &self.pg_inherits
    }

    /// Iterate over every `pg_index` row. Tests use this to assert the
    /// shape of indexes the DDL emitted; runtime callers don't need it.
    #[cfg(any(test, feature = "internal"))]
    pub fn pg_index_values(&self) -> impl Iterator<Item = &crate::pg_catalog::PgIndex> {
        self.pg_index.values()
    }

    /// Iterate over every `pg_constraint` row. Used by the `ON CONFLICT`
    /// validator to find PK/UNIQUE constraints for a relation.
    pub(crate) fn pg_constraint_values(
        &self,
    ) -> impl Iterator<Item = &crate::pg_catalog::PgConstraint> {
        self.pg_constraint.values()
    }

    /// Whether `c`'s index — the one on its relation named after it — is
    /// invalid (an `ALTER TABLE ONLY` key of a partitioned table whose
    /// partitions lack theirs). False when the catalog has no such index.
    pub(crate) fn constraint_index_invalid(&self, c: &crate::pg_catalog::PgConstraint) -> bool {
        self.pg_index.values().any(|i| {
            i.indrelid == c.conrelid
                && self.invalid_indexes.contains(&i.indexrelid)
                && self
                    .pg_class
                    .get(&i.indexrelid)
                    .is_some_and(|class| class.relname == c.conname)
        })
    }

    /// Names of every `pg_constraint` row attached to a relation. Returns
    /// the empty `Vec` if the schema or table is unknown.
    #[cfg(any(test, feature = "internal"))]
    pub fn pg_constraint_names_for_table(&self, schema: &str, name: &str) -> Vec<String> {
        let Some(nsoid) = self.namespace_oid(schema) else {
            return Vec::new();
        };
        let Some(class_oid) = self.class_by_qname.get(&(nsoid, name.to_owned())).copied() else {
            return Vec::new();
        };
        self.pg_constraint
            .values()
            .filter(|c| c.conrelid == class_oid)
            .map(|c| c.conname.clone())
            .collect()
    }

    #[cfg(any(test, feature = "internal"))]
    pub fn pg_proc(&self) -> &std::collections::HashMap<crate::oid::PgProcOid, PgProc> {
        &self.pg_proc
    }

    #[cfg(any(test, feature = "internal"))]
    pub fn pg_aggregate(
        &self,
    ) -> &std::collections::HashMap<crate::oid::PgProcOid, crate::pg_catalog::PgAggregate> {
        &self.pg_aggregate
    }

    #[cfg(any(test, feature = "internal"))]
    pub fn pg_operator(&self) -> &std::collections::HashMap<crate::oid::PgOperatorOid, PgOperator> {
        &self.pg_operator
    }

    #[cfg(any(test, feature = "internal"))]
    pub fn pg_cast(&self) -> &std::collections::HashMap<crate::oid::PgCastOid, PgCast> {
        &self.pg_cast
    }
}
