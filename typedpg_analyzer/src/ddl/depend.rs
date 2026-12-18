//! Dependencies between catalog objects (`pg_depend`, catalog/dependency.c
//! and pg_depend.c): recording what an object depends on, and the checks a
//! DROP makes against what depends on its targets.

use typedpg_pg_query::ast::{self, ObjectType};

use crate::oid::{PgCastOid, PgClassOid, PgGenericOid, PgOperatorOid, PgProcOid, PgTypeOid};
use crate::pg_catalog::{
    DepType, PG_CAST_RELID, PG_CLASS_RELID, PG_OPERATOR_RELID, PG_PROC_RELID, PG_TYPE_RELID,
    PgCatalog, PgDepend, RelKind,
};

/// The object a DROP names, as `(kind, oid)`, when it exists — two names of
/// one DROP that resolve to the same object are one target
/// (`RemoveObjects` / `performMultipleDeletions` look every name up before
/// deleting anything).
pub(crate) fn drop_target_identity(
    interp: &PgCatalog,
    obj_type: ObjectType,
    obj_node: Option<&typedpg_pg_query::ast::Node>,
) -> Option<(i32, u32)> {
    let kind = obj_type as i32;
    match (obj_type, obj_node?) {
        (
            ObjectType::ObjectTable
            | ObjectType::ObjectView
            | ObjectType::ObjectMatview
            | ObjectType::ObjectSequence
            | ObjectType::ObjectForeignTable
            | ObjectType::ObjectIndex,
            ast::Node::List(list),
        ) => {
            let (schema, name) = super::util::extract_names(&list.items, interp);
            let nsoid = interp.namespace_oid(&schema)?;
            let oid = interp.class_by_qname.get(&(nsoid, name))?;
            Some((kind, oid.get()))
        }
        (ObjectType::ObjectType | ObjectType::ObjectDomain, ast::Node::TypeName(tn)) => {
            let oid = super::util::resolve_type_name(tn, interp)?;
            Some((kind, oid.get()))
        }
        (
            ObjectType::ObjectFunction
            | ObjectType::ObjectProcedure
            | ObjectType::ObjectRoutine
            | ObjectType::ObjectAggregate,
            ast::Node::ObjectWithArgs(owa),
        ) => {
            let oid = super::functions::lookup_func_with_args(interp, obj_type, owa, true)
                .ok()
                .flatten()?;
            Some((kind, oid.get()))
        }
        (ObjectType::ObjectCollation, ast::Node::List(list)) => {
            let names: Vec<&str> = list
                .items
                .iter()
                .filter_map(|n| super::util::node_string(n.as_ref()))
                .collect();
            let (schema, name) = match names.as_slice() {
                [n] => (None, *n),
                [s, n] => (Some(*s), *n),
                _ => return None,
            };
            let oid = interp.resolve_collation(schema, name)?.oid;
            Some((kind, oid.get()))
        }
        (ObjectType::ObjectOperator, ast::Node::ObjectWithArgs(_)) => {
            let oid = super::drop::operator_target(interp, obj_node)?;
            Some((kind, oid.get()))
        }
        (ObjectType::ObjectExtension, ast::Node::String(s)) => {
            let oid = interp.extension_by_name.get(&s.sval)?;
            Some((kind, oid.get()))
        }
        (ObjectType::ObjectSchema, ast::Node::String(s)) => {
            let oid = interp.namespace_oid(&s.sval)?;
            Some((kind, oid.get()))
        }
        (
            ObjectType::ObjectTsconfiguration
            | ObjectType::ObjectTsdictionary
            | ObjectType::ObjectTsparser
            | ObjectType::ObjectTstemplate,
            ast::Node::List(list),
        ) => {
            let ts_kind = match obj_type {
                ObjectType::ObjectTsconfiguration => "c",
                ObjectType::ObjectTsdictionary => "d",
                ObjectType::ObjectTsparser => "p",
                _ => "t",
            };
            let oid = super::text_search::drop_target_oid(interp, ts_kind, &list.items)?;
            Some((kind, oid.get()))
        }
        (ObjectType::ObjectFdw, ast::Node::String(s)) => {
            let oid = interp.foreign_data.wrapper_oid(&s.sval)?;
            Some((kind, oid.get()))
        }
        (ObjectType::ObjectAccessMethod, ast::Node::String(s)) => {
            let oid = interp.access_method_oids.get(&s.sval)?;
            Some((kind, oid.get()))
        }
        // Objects the analyzer keeps by name only: an identity stable within
        // the statement, which no address resolves (`of_drop_target`).
        (ObjectType::ObjectForeignServer, ast::Node::String(s)) => {
            super::fdw::check_server(interp, &s.sval).ok()?;
            Some((kind, name_identity(&s.sval)))
        }
        (ObjectType::ObjectPublication, ast::Node::String(s)) => {
            interp.publications.iter().find(|p| p.name == s.sval)?;
            Some((kind, name_identity(&s.sval)))
        }
        (ObjectType::ObjectConversion | ObjectType::ObjectStatisticExt, ast::Node::List(list)) => {
            let names: Vec<&str> = list
                .items
                .iter()
                .filter_map(|n| super::util::node_string(n.as_ref()))
                .collect();
            let (schema, name) = match names.as_slice() {
                [n] => (None, *n),
                [s, n] => (Some(*s), *n),
                _ => return None,
            };
            let namespace = interp.schemas_for_lookup(schema).into_iter().find(|ns| {
                if obj_type == ObjectType::ObjectConversion {
                    interp
                        .conversions
                        .iter()
                        .any(|c| c.name == name && c.namespace == *ns)
                } else {
                    interp
                        .statistics
                        .iter()
                        .any(|st| st.name == name && st.namespace == *ns)
                }
            })?;
            Some((kind, name_identity(&format!("{}.{name}", namespace.get()))))
        }
        _ => None,
    }
}

/// An identity for an object kept by name: FNV-1a over `name`, with the
/// high bit set so it never collides with an OID the analyzer allocates.
fn name_identity(name: &str) -> u32 {
    let hash = name.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    hash | 0x8000_0000
}

/// PG's message when a DROP naming several objects is blocked
/// (`reportDependentObjects` without an original object).
pub(crate) fn multiple_targets_message(err: super::DdlError) -> super::DdlError {
    match err {
        super::DdlError::DependencyError(msg)
            if msg.starts_with("cannot drop ")
                && msg.contains(" because other objects depend on it") =>
        {
            // The DETAIL (what depends on what) stays.
            let detail = msg
                .split_once(" because other objects depend on it")
                .map(|(_, rest)| rest)
                .unwrap_or_default();
            super::DdlError::DependencyError(format!(
                "cannot drop desired object(s) because other objects depend on them{detail}"
            ))
        }
        other => other,
    }
}

/// An object `pg_depend` rows point at: `(classid, objid, objsubid)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ObjectAddress {
    pub classid: PgClassOid,
    pub objid: PgGenericOid,
    /// A column's `attnum`, 0 for the whole object.
    pub objsubid: i16,
}

impl ObjectAddress {
    pub(crate) fn new(classid: PgClassOid, oid: std::num::NonZeroU32, objsubid: i16) -> Self {
        Self {
            classid,
            objid: PgGenericOid::from_nonzero(oid),
            objsubid,
        }
    }
    pub(crate) fn proc(oid: PgProcOid) -> Self {
        Self::new(PG_PROC_RELID, oid.into_nonzero(), 0)
    }
    pub(crate) fn relation(oid: PgClassOid) -> Self {
        Self::new(PG_CLASS_RELID, oid.into_nonzero(), 0)
    }
    pub(crate) fn column(relid: PgClassOid, attnum: i16) -> Self {
        Self::new(PG_CLASS_RELID, relid.into_nonzero(), attnum)
    }
    pub(crate) fn type_(oid: PgTypeOid) -> Self {
        Self::new(PG_TYPE_RELID, oid.into_nonzero(), 0)
    }
    pub(crate) fn operator(oid: PgOperatorOid) -> Self {
        Self::new(PG_OPERATOR_RELID, oid.into_nonzero(), 0)
    }
    pub(crate) fn cast(oid: PgCastOid) -> Self {
        Self::new(PG_CAST_RELID, oid.into_nonzero(), 0)
    }
    pub(crate) fn language(oid: crate::oid::PgLanguageOid) -> Self {
        Self::new(crate::pg_catalog::PG_LANGUAGE_RELID, oid.into_nonzero(), 0)
    }
    pub(crate) fn collation(oid: crate::oid::PgCollationOid) -> Self {
        Self::new(crate::pg_catalog::PG_COLLATION_RELID, oid.into_nonzero(), 0)
    }
    pub(crate) fn namespace(oid: crate::oid::PgNamespaceOid) -> Self {
        Self::new(crate::pg_catalog::PG_NAMESPACE_RELID, oid.into_nonzero(), 0)
    }

    /// The address of what [`drop_target_identity`] found for `obj_type`.
    pub(crate) fn of_drop_target(obj_type: ObjectType, oid: u32) -> Option<Self> {
        let nz = std::num::NonZeroU32::new(oid)?;
        let classid = match obj_type {
            ObjectType::ObjectTable
            | ObjectType::ObjectView
            | ObjectType::ObjectMatview
            | ObjectType::ObjectSequence
            | ObjectType::ObjectForeignTable
            | ObjectType::ObjectIndex => PG_CLASS_RELID,
            ObjectType::ObjectType | ObjectType::ObjectDomain => PG_TYPE_RELID,
            ObjectType::ObjectFunction
            | ObjectType::ObjectProcedure
            | ObjectType::ObjectRoutine
            | ObjectType::ObjectAggregate => PG_PROC_RELID,
            ObjectType::ObjectOperator => PG_OPERATOR_RELID,
            ObjectType::ObjectCollation => crate::pg_catalog::PG_COLLATION_RELID,
            ObjectType::ObjectExtension => crate::pg_catalog::PG_EXTENSION_RELID,
            ObjectType::ObjectSchema => crate::pg_catalog::PG_NAMESPACE_RELID,
            ObjectType::ObjectTsconfiguration => PG_TS_CONFIG_RELID,
            ObjectType::ObjectTsdictionary => PG_TS_DICT_RELID,
            ObjectType::ObjectTsparser => PG_TS_PARSER_RELID,
            ObjectType::ObjectTstemplate => PG_TS_TEMPLATE_RELID,
            ObjectType::ObjectFdw => PG_FOREIGN_DATA_WRAPPER_RELID,
            ObjectType::ObjectAccessMethod => PG_AM_RELID,
            _ => return None,
        };
        Some(Self::new(classid, nz, 0))
    }
}

/// `FirstUnpinnedObjectId`: objects below it are pinned (the core of the
/// system, created by genbki); PG never records dependencies on them.
/// initdb's later objects (plpgsql, information_schema) are not pinned.
pub(crate) const FIRST_UNPINNED_OBJECT_ID: u32 = 12000;

/// `recordDependencyOn` for each of `referenced`, skipping pinned objects
/// and the depender itself — deduplicated as
/// `record_object_address_dependencies` and `recordDependencyOnExpr` do
/// (eliminate_duplicate_dependencies): a whole object referenced along
/// with a part of it (a relation and one of its columns) is recorded only
/// as the part.
pub(crate) fn record(
    interp: &mut PgCatalog,
    depender: ObjectAddress,
    referenced: impl IntoIterator<Item = ObjectAddress>,
    deptype: DepType,
) {
    let mut refs: Vec<ObjectAddress> = referenced
        .into_iter()
        .filter(|r| !is_pinned(*r))
        .filter(|r| (r.classid, r.objid) != (depender.classid, depender.objid))
        .collect();
    refs.sort();
    refs.dedup();
    let parts: std::collections::HashSet<(PgClassOid, PgGenericOid)> = refs
        .iter()
        .filter(|r| r.objsubid != 0)
        .map(|r| (r.classid, r.objid))
        .collect();
    refs.retain(|r| r.objsubid != 0 || !parts.contains(&(r.classid, r.objid)));
    for r in refs {
        interp.add_dependency(PgDepend {
            classid: depender.classid,
            objid: depender.objid,
            objsubid: depender.objsubid,
            refclassid: r.classid,
            refobjid: r.objid,
            refobjsubid: r.objsubid,
            deptype,
        });
    }
}

/// `deleteDependencyRecordsFor(..., skipExtensionDeps = true)`: forget what
/// `depender` depends on — before a CREATE OR REPLACE records it anew —
/// keeping its extension membership.
pub(crate) fn forget_dependencies_of(interp: &mut PgCatalog, depender: ObjectAddress) {
    interp.pg_depend.retain(|d| {
        !(d.classid == depender.classid
            && d.objid == depender.objid
            && !matches!(d.deptype, DepType::Extension))
    });
}

// ─── Expression references ─────────────────────────────────────────────────

/// An object an analyzed expression refers to (what
/// `find_expr_references_walker` would record): a catalog object, or a
/// column of a relation by name (resolved to its attnum when recorded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reference {
    Object(ObjectAddress),
    Column(PgClassOid, String),
    /// An object the analyzer keeps by name (a text search configuration
    /// a `regconfig` literal names, ...).
    Named(NamedObject),
}

thread_local! {
    /// The references collected by the innermost active [`collect`].
    static COLLECTOR: std::cell::RefCell<Option<Vec<Reference>>> =
        const { std::cell::RefCell::new(None) };
}

fn push(reference: Reference) {
    COLLECTOR.with(|c| {
        if let Some(refs) = c.borrow_mut().as_mut() {
            refs.push(reference);
        }
    });
}

/// The analyzer resolved a reference to `addr` (a function, operator,
/// relation, type ...). A no-op outside [`collect`].
pub(crate) fn note(addr: ObjectAddress) {
    push(Reference::Object(addr));
}

/// The analyzer resolved a reference to column `name` of relation `relid`.
pub(crate) fn note_column(relid: PgClassOid, name: &str) {
    let active = COLLECTOR.with(|c| c.borrow().is_some());
    if active {
        push(Reference::Column(relid, name.to_owned()));
    }
}

/// A `regconfig` / `regdictionary` literal named text search object
/// `kind` (`c` / `d`) `name`, found along the search path.
pub(crate) fn note_ts_object(interp: &PgCatalog, kind: &str, schema: Option<&str>, name: &str) {
    let active = COLLECTOR.with(|c| c.borrow().is_some());
    if !active {
        return;
    }
    let found = interp.schemas_for_lookup(schema).into_iter().find(|ns| {
        interp
            .pg_ts_objects
            .iter()
            .any(|o| o.kind == kind && o.name == name && o.namespace == *ns)
    });
    if let Some(namespace) = found {
        push(Reference::Named(NamedObject::TsObject {
            kind: kind.to_owned(),
            name: name.to_owned(),
            namespace,
        }));
    }
}

/// Run `f` (an analysis) and return what it referred to.
pub(crate) fn collect<R>(f: impl FnOnce() -> R) -> (R, Vec<Reference>) {
    let outer = COLLECTOR.with(|c| c.replace(Some(Vec::new())));
    // What an internal analysis reads isn't the statement's range table.
    // Nor are its nodes the query's: their offsets are in another text.
    let result = crate::type_facts::suspended(|| crate::privileges::suspended(f));
    let refs = COLLECTOR.with(|c| c.replace(outer)).unwrap_or_default();
    (result, refs)
}

/// [`collect`] for the query being *defined* (a view's): its references
/// are recorded, and so is what reading it later requires (the analysis
/// isn't a statement's, so the statement collector stays off; its own
/// sub-analyses still are and stay out).
pub(crate) fn collect_defined<R>(f: impl FnOnce() -> R) -> (R, Vec<Reference>) {
    let outer = COLLECTOR.with(|c| c.replace(Some(Vec::new())));
    let result = f();
    let refs = COLLECTOR.with(|c| c.replace(outer)).unwrap_or_default();
    (result, refs)
}

/// `recordDependencyOnExpr`: `depender` depends on what an expression
/// referred to (`refs`, from [`collect`]).
pub(crate) fn record_references(
    interp: &mut PgCatalog,
    depender: ObjectAddress,
    refs: &[Reference],
    deptype: DepType,
) {
    let addrs = reference_addresses(interp, refs);
    record(interp, depender, addrs, deptype);
}

/// The attnum of system column `name` (sysattr.h), which an expression
/// reading it depends on like on any column.
pub(crate) fn system_attnum(name: &str) -> Option<i16> {
    Some(match name {
        "ctid" => -1,
        "xmin" => -2,
        "cmin" => -3,
        "xmax" => -4,
        "cmax" => -5,
        "tableoid" => -6,
        _ => return None,
    })
}

/// The objects `refs` name, as they are now.
pub(crate) fn reference_addresses(interp: &PgCatalog, refs: &[Reference]) -> Vec<ObjectAddress> {
    let mut addrs: Vec<ObjectAddress> = Vec::new();
    for r in refs {
        match r {
            Reference::Object(a) => addrs.push(*a),
            Reference::Column(relid, name) => addrs.extend(
                interp
                    .attribute_by_name(*relid, name)
                    .map(|a| a.attnum)
                    .or_else(|| system_attnum(name))
                    .map(|attnum| ObjectAddress::column(*relid, attnum)),
            ),
            Reference::Named(object) => addrs.extend(named_address_of(interp, object)),
        }
    }
    addrs
}

// ─── Objects without an OID in the analyzer ────────────────────────────────

/// `pg_constraint`.
pub(crate) const PG_CONSTRAINT_RELID: PgClassOid = PgClassOid::from_raw(2606);
/// `pg_policy`.
pub(crate) const PG_POLICY_RELID: PgClassOid = PgClassOid::from_raw(3256);
/// `pg_statistic_ext`.
pub(crate) const PG_STATISTIC_EXT_RELID: PgClassOid = PgClassOid::from_raw(3381);
/// `pg_rewrite`.
pub(crate) const PG_REWRITE_RELID: PgClassOid = PgClassOid::from_raw(2618);
/// `pg_trigger`.
pub(crate) const PG_TRIGGER_RELID: PgClassOid = PgClassOid::from_raw(2620);
/// `pg_publication_rel`.
pub(crate) const PG_PUBLICATION_REL_RELID: PgClassOid = PgClassOid::from_raw(6106);
/// `pg_opclass`.
pub(crate) const PG_OPCLASS_RELID: PgClassOid = PgClassOid::from_raw(2616);
/// `pg_opfamily`.
pub(crate) const PG_OPFAMILY_RELID: PgClassOid = PgClassOid::from_raw(2753);
/// `pg_ts_config`.
pub(crate) const PG_TS_CONFIG_RELID: PgClassOid = PgClassOid::from_raw(3602);
/// `pg_ts_dict`.
pub(crate) const PG_TS_DICT_RELID: PgClassOid = PgClassOid::from_raw(3600);
/// `pg_ts_parser`.
pub(crate) const PG_TS_PARSER_RELID: PgClassOid = PgClassOid::from_raw(3601);
/// `pg_ts_template`.
pub(crate) const PG_TS_TEMPLATE_RELID: PgClassOid = PgClassOid::from_raw(3764);
/// `pg_am`.
pub(crate) const PG_AM_RELID: PgClassOid = PgClassOid::from_raw(2601);
/// `pg_foreign_data_wrapper`.
pub(crate) const PG_FOREIGN_DATA_WRAPPER_RELID: PgClassOid = PgClassOid::from_raw(2328);
/// `pg_transform`.
pub(crate) const PG_TRANSFORM_RELID: PgClassOid = PgClassOid::from_raw(3576);

/// The catalog of a text search object of `kind` (`c`, `d`, `p`, `t`).
fn ts_classid(kind: &str) -> PgClassOid {
    match kind {
        "c" => PG_TS_CONFIG_RELID,
        "d" => PG_TS_DICT_RELID,
        "p" => PG_TS_PARSER_RELID,
        _ => PG_TS_TEMPLATE_RELID,
    }
}

/// The OID of an object its creation hasn't stored yet (the creation
/// assigns a fresh one, or keeps the replaced object's).
pub(crate) const PENDING_OID: PgGenericOid = PgGenericOid::from_raw(u32::MAX);

/// A catalog object the analyzer keeps in a collection of its own rather
/// than a `pg_class` / `pg_proc` / ... row, as named now: the key its
/// identity — the OID it got at creation, which no rename changes, as in PG
/// — is looked up by. `pg_depend` rows name the OID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NamedObject {
    Policy {
        relid: PgClassOid,
        name: String,
    },
    Rule {
        relid: PgClassOid,
        name: String,
    },
    Trigger {
        relid: PgClassOid,
        name: String,
    },
    DomainConstraint {
        typid: PgTypeOid,
        name: String,
    },
    PublicationRel {
        publication: String,
        relid: PgClassOid,
    },
    /// An operator class.
    Opclass {
        name: String,
        namespace: crate::oid::PgNamespaceOid,
        method: String,
    },
    /// An operator family.
    Opfamily {
        name: String,
        namespace: crate::oid::PgNamespaceOid,
        method: String,
    },
    /// A text search configuration (`c`), dictionary (`d`), parser (`p`)
    /// or template (`t`).
    TsObject {
        kind: String,
        name: String,
        namespace: crate::oid::PgNamespaceOid,
    },
    /// An access method a migration created.
    AccessMethod {
        name: String,
    },
    /// A foreign-data wrapper.
    ForeignDataWrapper {
        name: String,
    },
    /// An extended statistics object.
    Statistics {
        name: String,
        namespace: crate::oid::PgNamespaceOid,
    },
    /// A transform (`pg_transform`), by type and language.
    Transform {
        typ: PgTypeOid,
        lang: String,
    },
}

impl NamedObject {
    fn classid(&self) -> PgClassOid {
        match self {
            NamedObject::Policy { .. } => PG_POLICY_RELID,
            NamedObject::Rule { .. } => PG_REWRITE_RELID,
            NamedObject::Trigger { .. } => PG_TRIGGER_RELID,
            NamedObject::DomainConstraint { .. } => PG_CONSTRAINT_RELID,
            NamedObject::PublicationRel { .. } => PG_PUBLICATION_REL_RELID,
            NamedObject::Opclass { .. } => PG_OPCLASS_RELID,
            NamedObject::Opfamily { .. } => PG_OPFAMILY_RELID,
            NamedObject::TsObject { kind, .. } => ts_classid(kind),
            NamedObject::AccessMethod { .. } => PG_AM_RELID,
            NamedObject::ForeignDataWrapper { .. } => PG_FOREIGN_DATA_WRAPPER_RELID,
            NamedObject::Statistics { .. } => PG_STATISTIC_EXT_RELID,
            NamedObject::Transform { .. } => PG_TRANSFORM_RELID,
        }
    }

    /// The object's OID, when it exists.
    fn oid(&self, interp: &PgCatalog) -> Option<PgGenericOid> {
        match self {
            NamedObject::Policy { relid, name } => interp
                .policies
                .get(relid)?
                .iter()
                .find(|p| &p.name == name)
                .map(|p| p.oid),
            NamedObject::Rule { relid, name } => interp
                .rules
                .get(relid)?
                .iter()
                .find(|r| &r.name == name)
                .map(|r| r.oid),
            NamedObject::Trigger { relid, name } => interp
                .triggers
                .get(relid)?
                .iter()
                .find(|t| &t.name == name)
                .map(|t| t.oid),
            NamedObject::DomainConstraint { typid, name } => interp
                .domain_constraints
                .get(typid)?
                .iter()
                .find(|c| &c.name == name)
                .map(|c| c.oid),
            NamedObject::PublicationRel { publication, relid } => interp
                .publications
                .iter()
                .find(|p| &p.name == publication)?
                .relation_oid(*relid),
            NamedObject::Opclass {
                name,
                namespace,
                method,
            } => interp
                .pg_opclass
                .iter()
                .find(|c| {
                    &c.opcname == name && c.opcnamespace == *namespace && &c.opcmethod == method
                })
                .map(|c| PgGenericOid::from_nonzero(c.oid.into_nonzero())),
            NamedObject::Opfamily {
                name,
                namespace,
                method,
            } => interp
                .pg_opfamily
                .iter()
                .find(|f| {
                    &f.opfname == name && f.opfnamespace == *namespace && &f.opfmethod == method
                })
                .map(|f| f.oid),
            NamedObject::TsObject {
                kind,
                name,
                namespace,
            } => interp
                .pg_ts_objects
                .iter()
                .find(|o| &o.kind == kind && &o.name == name && o.namespace == *namespace)
                .map(|o| o.oid),
            NamedObject::AccessMethod { name } => interp.access_method_oids.get(name).copied(),
            NamedObject::ForeignDataWrapper { name } => interp.foreign_data.wrapper_oid(name),
            NamedObject::Statistics { name, namespace } => interp
                .statistics
                .iter()
                .find(|s| &s.name == name && s.namespace == *namespace)
                .map(|s| s.oid),
            NamedObject::Transform { typ, lang } => {
                super::languages::transform_oid(interp, *typ, lang)
            }
        }
    }
}

/// The object whose identity is `addr`, as named now.
pub(crate) fn named_object_at(interp: &PgCatalog, addr: ObjectAddress) -> Option<NamedObject> {
    let oid = addr.objid;
    match addr.classid {
        c if c == PG_POLICY_RELID => interp.policies.iter().find_map(|(relid, ps)| {
            ps.iter()
                .find(|p| p.oid == oid)
                .map(|p| NamedObject::Policy {
                    relid: *relid,
                    name: p.name.clone(),
                })
        }),
        c if c == PG_REWRITE_RELID => interp.rules.iter().find_map(|(relid, rs)| {
            rs.iter().find(|r| r.oid == oid).map(|r| NamedObject::Rule {
                relid: *relid,
                name: r.name.clone(),
            })
        }),
        c if c == PG_TRIGGER_RELID => interp.triggers.iter().find_map(|(relid, ts)| {
            ts.iter()
                .find(|t| t.oid == oid)
                .map(|t| NamedObject::Trigger {
                    relid: *relid,
                    name: t.name.clone(),
                })
        }),
        c if c == PG_CONSTRAINT_RELID => {
            interp.domain_constraints.iter().find_map(|(typid, cs)| {
                cs.iter()
                    .find(|c| c.oid == oid)
                    .map(|c| NamedObject::DomainConstraint {
                        typid: *typid,
                        name: c.name.clone(),
                    })
            })
        }
        c if c == PG_PUBLICATION_REL_RELID => interp.publications.iter().find_map(|p| {
            p.relation_with_oid(oid)
                .map(|relid| NamedObject::PublicationRel {
                    publication: p.name.clone(),
                    relid,
                })
        }),
        c if c == PG_OPCLASS_RELID => interp
            .pg_opclass
            .iter()
            .find(|c| c.oid.get() == oid.get())
            .map(|c| NamedObject::Opclass {
                name: c.opcname.clone(),
                namespace: c.opcnamespace,
                method: c.opcmethod.clone(),
            }),
        c if c == PG_OPFAMILY_RELID => {
            interp
                .pg_opfamily
                .iter()
                .find(|f| f.oid == oid)
                .map(|f| NamedObject::Opfamily {
                    name: f.opfname.clone(),
                    namespace: f.opfnamespace,
                    method: f.opfmethod.clone(),
                })
        }
        c if [
            PG_TS_CONFIG_RELID,
            PG_TS_DICT_RELID,
            PG_TS_PARSER_RELID,
            PG_TS_TEMPLATE_RELID,
        ]
        .contains(&c) =>
        {
            interp
                .pg_ts_objects
                .iter()
                .find(|o| o.oid == oid && ts_classid(&o.kind) == c)
                .map(|o| NamedObject::TsObject {
                    kind: o.kind.clone(),
                    name: o.name.clone(),
                    namespace: o.namespace,
                })
        }
        c if c == PG_AM_RELID => interp
            .access_method_oids
            .iter()
            .find(|(_, o)| **o == oid)
            .map(|(name, _)| NamedObject::AccessMethod { name: name.clone() }),
        c if c == PG_FOREIGN_DATA_WRAPPER_RELID => interp
            .foreign_data
            .wrapper_named(oid)
            .map(|name| NamedObject::ForeignDataWrapper { name }),
        c if c == PG_TRANSFORM_RELID => {
            interp
                .transforms
                .iter()
                .find(|(_, _, o)| *o == oid)
                .map(|(typ, lang, _)| NamedObject::Transform {
                    typ: *typ,
                    lang: lang.clone(),
                })
        }
        c if c == PG_STATISTIC_EXT_RELID => {
            interp
                .statistics
                .iter()
                .find(|s| s.oid == oid)
                .map(|s| NamedObject::Statistics {
                    name: s.name.clone(),
                    namespace: s.namespace,
                })
        }
        _ => None,
    }
}

/// The identity of `object`, if it exists. `None` too for a built-in
/// operator class or family (pinned in `pg_catalog`), which nothing
/// records dependencies on. A built-in text search object has its seeded
/// OID: initdb's snowball dictionaries and configurations aren't pinned,
/// and depend on one another.
pub(crate) fn named_address_of(interp: &PgCatalog, object: &NamedObject) -> Option<ObjectAddress> {
    if let NamedObject::Opclass { namespace, .. } | NamedObject::Opfamily { namespace, .. } = object
        && interp.namespace_name(*namespace) == Some("pg_catalog")
    {
        return None;
    }
    let oid = object.oid(interp)?;
    Some(ObjectAddress::new(object.classid(), oid.into_nonzero(), 0))
}

/// Whether the object at `addr` still exists.
pub(crate) fn object_exists(interp: &PgCatalog, addr: ObjectAddress) -> bool {
    exists(interp, addr)
}

/// The identity of `object` as the depender of new dependencies: what it
/// depended on before (an earlier definition, CREATE OR REPLACE) is
/// forgotten.
pub(crate) fn named_object(
    interp: &mut PgCatalog,
    object: NamedObject,
) -> Result<ObjectAddress, super::DdlError> {
    let addr = named_address_of(interp, &object).ok_or_else(|| {
        super::DdlError::Internal(format!("{object:?} has no identity to depend from"))
    })?;
    forget_dependencies_of(interp, addr);
    Ok(addr)
}

/// DROP of an object kept in a collection of its own (an operator class
/// or family): what depends on it needs CASCADE; a built-in one is
/// required by the database system.
pub(crate) fn drop_named(
    interp: &mut PgCatalog,
    object: NamedObject,
    cascade: bool,
) -> Result<(), super::DdlError> {
    let Some(oid) = object.oid(interp) else {
        return Ok(());
    };
    let addr = ObjectAddress::new(object.classid(), oid.into_nonzero(), 0);
    let desc = describe(interp, addr);
    if named_address_of(interp, &object).is_none() {
        return Err(super::DdlError::DependencyError(format!(
            "cannot drop {desc} because it is required by the database system"
        )));
    }
    check_not_owned(interp, addr, &desc)?;
    drop_dependents(interp, addr, &desc, cascade)?;
    delete_named(interp, &object);
    interp.remove_dependencies_of(addr.classid, addr.objid);
    Ok(())
}

/// DROP TEXT SEARCH CONFIGURATION / DICTIONARY: what depends on it (a
/// configuration's mapping, an index's `regconfig`) needs CASCADE.
pub(crate) fn drop_ts_object(
    interp: &mut PgCatalog,
    kind: &str,
    name: &str,
    namespace: crate::oid::PgNamespaceOid,
    cascade: bool,
) -> Result<(), super::DdlError> {
    let object = NamedObject::TsObject {
        kind: kind.to_owned(),
        name: name.to_owned(),
        namespace,
    };
    let Some(addr) = named_address_of(interp, &object) else {
        return Ok(());
    };
    let desc = describe(interp, addr);
    // An extension's member goes only with it.
    check_not_owned(interp, addr, &desc)?;
    drop_dependents(interp, addr, &desc, cascade)?;
    interp.remove_dependencies_of(addr.classid, addr.objid);
    Ok(())
}

// ─── DROP ──────────────────────────────────────────────────────────────────

/// Whether the object `addr` names still exists.
pub(crate) fn exists(interp: &PgCatalog, addr: ObjectAddress) -> bool {
    let oid = addr.objid.get();
    match addr.classid {
        c if c == PG_PROC_RELID => {
            PgProcOid::new(oid).is_some_and(|o| interp.pg_proc.contains_key(&o))
        }
        c if c == PG_OPERATOR_RELID => {
            PgOperatorOid::new(oid).is_some_and(|o| interp.pg_operator.contains_key(&o))
        }
        c if c == PG_CAST_RELID => {
            PgCastOid::new(oid).is_some_and(|o| interp.pg_cast.contains_key(&o))
        }
        c if c == crate::pg_catalog::PG_LANGUAGE_RELID => {
            crate::oid::PgLanguageOid::new(oid).is_some_and(|o| interp.pg_language.contains_key(&o))
        }
        c if c == PG_TYPE_RELID => {
            PgTypeOid::new(oid).is_some_and(|o| interp.pg_type.contains_key(&o))
        }
        c if c == crate::pg_catalog::PG_COLLATION_RELID => crate::oid::PgCollationOid::new(oid)
            .is_some_and(|o| interp.pg_collation.contains_key(&o)),
        c if c == crate::pg_catalog::PG_NAMESPACE_RELID => {
            crate::oid::PgNamespaceOid::new(oid).is_some_and(|o| interp.namespace_name(o).is_some())
        }
        c if c == crate::pg_catalog::PG_EXTENSION_RELID => crate::oid::PgExtensionOid::new(oid)
            .is_some_and(|o| interp.pg_extension.contains_key(&o)),
        c if c == PG_CLASS_RELID => PgClassOid::new(oid).is_some_and(|relid| {
            interp.pg_class.contains_key(&relid)
                && (addr.objsubid == 0
                    || interp
                        .attributes_of(relid)
                        .iter()
                        .any(|a| a.attnum == addr.objsubid))
        }),
        c if c == PG_CONSTRAINT_RELID => {
            crate::oid::PgConstraintOid::new(oid)
                .is_some_and(|o| interp.pg_constraint.contains_key(&o))
                || named_object_at(interp, addr).is_some()
        }
        _ => named_object_at(interp, addr).is_some(),
    }
}

/// `name` in namespace `namespace`, qualified — as getObjectDescription
/// renders it — unless `visible` (the first object of its name along the
/// search path).
fn qualify_unless_visible(
    interp: &PgCatalog,
    namespace: crate::oid::PgNamespaceOid,
    name: &str,
    visible: bool,
) -> String {
    match interp.namespace_name(namespace) {
        Some(ns) if !visible => typedpg_core::QualifiedName::new(ns, name).to_string(),
        _ => typedpg_core::quote_identifier(name),
    }
}

/// Relation `relid`'s name as getRelationDescription renders it: qualified
/// unless it is visible (RelationIsVisible).
pub(crate) fn relation_display_name(interp: &PgCatalog, relid: PgClassOid) -> String {
    let Some(c) = interp.pg_class.get(&relid) else {
        return String::new();
    };
    let visible = interp
        .schemas_for_lookup(None)
        .into_iter()
        .find_map(|ns| interp.class_by_qname.get(&(ns, c.relname.clone())))
        == Some(&relid);
    qualify_unless_visible(interp, c.relnamespace, &c.relname, visible)
}

/// Routine `oid` as format_procedure renders it — `name(type,type)`, the
/// name qualified unless the routine is visible (FunctionIsVisible: no
/// routine of its name and argument types comes earlier on the search
/// path).
pub(crate) fn function_signature(interp: &PgCatalog, oid: PgProcOid) -> String {
    let Some(p) = interp.pg_proc.get(&oid) else {
        return String::new();
    };
    let visible = interp
        .schemas_for_function_lookup(None)
        .into_iter()
        .find_map(|ns| {
            interp
                .pg_proc
                .values()
                .find(|q| {
                    q.pronamespace == ns && q.proname == p.proname && q.proargtypes == p.proargtypes
                })
                .map(|q| q.oid)
        })
        == Some(oid);
    let args: Vec<String> = p
        .proargtypes
        .iter()
        .map(|&t| super::util::format_type_for_message(interp, t))
        .collect();
    format!(
        "{}({})",
        qualify_unless_visible(interp, p.pronamespace, &p.proname, visible),
        args.join(",")
    )
}

/// `getObjectDescription` (objectaddress.c), for the objects dependencies
/// connect.
pub(crate) fn describe(interp: &PgCatalog, addr: ObjectAddress) -> String {
    let oid = addr.objid.get();
    let type_name = |t: PgTypeOid| super::util::format_type_for_message(interp, t);
    let relation = |relid: PgClassOid| -> (String, String) {
        let Some(c) = interp.pg_class.get(&relid) else {
            return ("relation".into(), String::new());
        };
        let kind = match c.relkind {
            RelKind::View => "view",
            RelKind::MaterializedView => "materialized view",
            RelKind::Sequence => "sequence",
            RelKind::Index | RelKind::PartitionedIndex => "index",
            RelKind::CompositeType => "composite type",
            RelKind::ForeignTable => "foreign table",
            _ => "table",
        };
        (kind.into(), relation_display_name(interp, relid))
    };
    match addr.classid {
        c if c == PG_PROC_RELID => {
            let Some(p) = PgProcOid::new(oid).and_then(|o| interp.pg_proc.get(&o)) else {
                return "function".into();
            };
            let kind = if p.prokind == crate::pg_catalog::ProKind::Procedure {
                "procedure"
            } else {
                "function"
            };
            format!("{kind} {}", function_signature(interp, p.oid))
        }
        c if c == PG_OPERATOR_RELID => {
            let Some(o) = PgOperatorOid::new(oid).and_then(|o| interp.pg_operator.get(&o)) else {
                return "operator".into();
            };
            let left = o.oprleft.map_or_else(|| "NONE".to_owned(), type_name);
            // format_operator: qualified unless OperatorIsVisible (no
            // operator of its name and operand types earlier on the path).
            let visible = interp
                .schemas_for_function_lookup(None)
                .into_iter()
                .find_map(|ns| {
                    interp
                        .operator_by_qname
                        .get(&(ns, o.oprname.clone()))?
                        .iter()
                        .copied()
                        .find(|op| {
                            interp
                                .pg_operator
                                .get(op)
                                .is_some_and(|x| x.oprleft == o.oprleft && x.oprright == o.oprright)
                        })
                })
                == Some(o.oid);
            let name = match interp.namespace_name(o.oprnamespace) {
                Some(ns) if !visible => {
                    format!("{}.{}", typedpg_core::quote_identifier(ns), o.oprname)
                }
                _ => o.oprname.clone(),
            };
            format!("operator {name}({left},{})", type_name(o.oprright))
        }
        c if c == crate::pg_catalog::PG_LANGUAGE_RELID => {
            match crate::oid::PgLanguageOid::new(oid).and_then(|o| interp.pg_language.get(&o)) {
                Some(l) => format!("language {}", l.lanname),
                None => "language".into(),
            }
        }
        c if c == PG_CAST_RELID => match PgCastOid::new(oid).and_then(|o| interp.pg_cast.get(&o)) {
            Some(cast) => format!(
                "cast from {} to {}",
                type_name(cast.castsource),
                type_name(cast.casttarget)
            ),
            None => "cast".into(),
        },
        c if c == PG_TYPE_RELID => match PgTypeOid::new(oid) {
            Some(t) => format!("type {}", type_name(t)),
            None => "type".into(),
        },
        c if c == crate::pg_catalog::PG_COLLATION_RELID => {
            let Some(coll) =
                crate::oid::PgCollationOid::new(oid).and_then(|o| interp.pg_collation.get(&o))
            else {
                return "collation".into();
            };
            // CollationIsVisible: the first collation of its name along
            // the search path.
            let visible = interp
                .resolve_collation(None, &coll.collname)
                .map(|c| c.oid)
                == Some(coll.oid);
            format!(
                "collation {}",
                qualify_unless_visible(interp, coll.collnamespace, &coll.collname, visible)
            )
        }
        // getObjectDescription: `schema %s`, the name neither qualified
        // nor quoted.
        c if c == crate::pg_catalog::PG_NAMESPACE_RELID => {
            match crate::oid::PgNamespaceOid::new(oid).and_then(|o| interp.namespace_name(o)) {
                Some(name) => format!("schema {name}"),
                None => "schema".into(),
            }
        }
        c if c == PG_CLASS_RELID => {
            let Some(relid) = PgClassOid::new(oid) else {
                return "relation".into();
            };
            let (kind, name) = relation(relid);
            if addr.objsubid == 0 {
                return format!("{kind} {name}");
            }
            let column = interp
                .attributes_of(relid)
                .iter()
                .find(|a| a.attnum == addr.objsubid)
                .map(|a| a.attname.clone())
                .or_else(|| {
                    crate::pg_catalog::SYSTEM_COLUMNS
                        .iter()
                        .find(|(_, _, n)| *n == addr.objsubid)
                        .map(|(name, _, _)| (*name).to_owned())
                })
                .unwrap_or_default();
            format!("column {column} of {kind} {name}")
        }
        c if c == PG_CONSTRAINT_RELID => {
            if let Some(con) =
                crate::oid::PgConstraintOid::new(oid).and_then(|o| interp.pg_constraint.get(&o))
            {
                let (_, table) = relation(con.conrelid);
                return format!("constraint {} on table {table}", con.conname);
            }
            match named_object_at(interp, addr) {
                Some(NamedObject::DomainConstraint { name, .. }) => format!("constraint {name}"),
                _ => "constraint".into(),
            }
        }
        _ => match named_object_at(interp, addr) {
            Some(NamedObject::Policy { relid, name }) => {
                format!("policy {name} on table {}", relation(relid).1)
            }
            Some(NamedObject::Rule { relid, name }) => {
                format!("rule {name} on {} {}", relation(relid).0, relation(relid).1)
            }
            Some(NamedObject::Trigger { relid, name }) => {
                format!(
                    "trigger {name} on {} {}",
                    relation(relid).0,
                    relation(relid).1
                )
            }
            Some(NamedObject::PublicationRel { publication, relid }) => format!(
                "publication of table {} in publication {publication}",
                relation(relid).1
            ),
            Some(NamedObject::Opclass {
                name,
                namespace,
                method,
            }) => {
                // OpclassIsVisible: the first of its name for the method.
                let visible = interp.schemas_for_lookup(None).into_iter().find(|ns| {
                    interp.pg_opclass.iter().any(|c| {
                        c.opcname == name && c.opcnamespace == *ns && c.opcmethod == method
                    })
                }) == Some(namespace);
                format!(
                    "operator class {} for access method {method}",
                    qualify_unless_visible(interp, namespace, &name, visible)
                )
            }
            Some(NamedObject::Opfamily {
                name,
                namespace,
                method,
            }) => {
                // OpfamilyIsVisible: the first of its name for the method.
                let visible = interp.schemas_for_lookup(None).into_iter().find(|ns| {
                    interp.pg_opfamily.iter().any(|f| {
                        f.opfname == name && f.opfnamespace == *ns && f.opfmethod == method
                    })
                }) == Some(namespace);
                format!(
                    "operator family {} for access method {method}",
                    qualify_unless_visible(interp, namespace, &name, visible)
                )
            }
            Some(NamedObject::TsObject {
                kind,
                name,
                namespace,
            }) => {
                // TSDictionaryIsVisible / TSConfigIsVisible.
                let visible = interp.schemas_for_lookup(None).into_iter().find(|ns| {
                    interp
                        .pg_ts_objects
                        .iter()
                        .any(|o| o.kind == kind && o.name == name && o.namespace == *ns)
                }) == Some(namespace);
                format!(
                    "text search {} {}",
                    match kind.as_str() {
                        "c" => "configuration",
                        "d" => "dictionary",
                        "p" => "parser",
                        _ => "template",
                    },
                    qualify_unless_visible(interp, namespace, &name, visible)
                )
            }
            Some(NamedObject::AccessMethod { name }) => format!("access method {name}"),
            Some(NamedObject::ForeignDataWrapper { name }) => {
                format!("foreign-data wrapper {name}")
            }
            Some(NamedObject::Statistics { name, namespace }) => {
                // StatisticsObjIsVisible: the first of its name on the path.
                let visible = interp.schemas_for_lookup(None).into_iter().find(|ns| {
                    interp
                        .statistics
                        .iter()
                        .any(|s| s.name == name && s.namespace == *ns)
                }) == Some(namespace);
                format!(
                    "statistics object {}",
                    qualify_unless_visible(interp, namespace, &name, visible)
                )
            }
            // getObjectDescription: "transform for %s language %s".
            Some(NamedObject::Transform { typ, lang }) => {
                format!("transform for {} language {lang}", type_name(typ))
            }
            _ => "object".into(),
        },
    }
}

/// A column default (`classid = pg_class`, `objsubid = attnum`) is described
/// as PG's pg_attrdef row is — unless the column is generated, in which case
/// the column itself is the dependent.
pub(crate) fn describe_dependent(interp: &PgCatalog, addr: ObjectAddress) -> String {
    // findDependentObjects: an extension's member stands for its extension,
    // which the DROP would take instead.
    if let Some(ext) = owning_extension(interp, addr) {
        return describe_extension(interp, ext);
    }
    if addr.classid == PG_CLASS_RELID
        && addr.objsubid > 0
        && let Some(relid) = PgClassOid::new(addr.objid.get())
        && let Some(attr) = interp
            .attributes_of(relid)
            .iter()
            .find(|a| a.attnum == addr.objsubid)
        && attr.attgenerated.is_none()
    {
        let table = interp
            .pg_class
            .get(&relid)
            .map(|c| c.relname.clone())
            .unwrap_or_default();
        return format!("default value for column {} of table {table}", attr.attname);
    }
    // An index backing a constraint is part of it (DEPENDENCY_INTERNAL):
    // reportDependentObjects names the constraint.
    if addr.classid == PG_CLASS_RELID
        && addr.objsubid == 0
        && let Some(index) = PgClassOid::new(addr.objid.get())
        && let Some(table) = interp.pg_index.get(&index).map(|i| i.indrelid)
        && let Some(name) = interp.pg_class.get(&index).map(|c| &c.relname)
        && interp.pg_constraint.values().any(|c| {
            c.conrelid == table
                && &c.conname == name
                && matches!(
                    c.contype,
                    crate::pg_catalog::ConType::PrimaryKey
                        | crate::pg_catalog::ConType::Unique
                        | crate::pg_catalog::ConType::Exclusion
                )
        })
    {
        return format!(
            "constraint {name} on table {}",
            relation_display_name(interp, table)
        );
    }
    describe(interp, addr)
}

thread_local! {
    /// Every object the current DROP statement names: dependencies among
    /// them need no CASCADE (performMultipleDeletions).
    static DROP_TARGETS: std::cell::RefCell<Vec<ObjectAddress>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Run a DROP statement's body with `targets` as the objects it names.
pub(crate) fn with_drop_targets<R>(targets: Vec<ObjectAddress>, f: impl FnOnce() -> R) -> R {
    let outer = DROP_TARGETS.with(|t| t.replace(targets));
    let result = f();
    DROP_TARGETS.with(|t| t.replace(outer));
    result
}

thread_local! {
    /// The objects a DROP is deleting right now (the target and the
    /// dependents being cascaded to), so a dependency cycle — a serial
    /// column's default and its sequence — ends.
    static IN_PROGRESS: std::cell::RefCell<Vec<ObjectAddress>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn in_progress(addr: ObjectAddress) -> bool {
    IN_PROGRESS.with(|p| {
        p.borrow()
            .iter()
            .any(|x| x.classid == addr.classid && x.objid == addr.objid)
    })
}

/// Run `f` with `addr` marked as being deleted.
fn while_deleting<R>(addr: ObjectAddress, f: impl FnOnce() -> R) -> R {
    IN_PROGRESS.with(|p| p.borrow_mut().push(addr));
    let result = f();
    IN_PROGRESS.with(|p| {
        p.borrow_mut().pop();
    });
    result
}

/// The objects the DROP running now deletes together.
pub(crate) fn drop_targets() -> Vec<ObjectAddress> {
    DROP_TARGETS.with(|t| t.borrow().clone())
}

fn is_drop_target(addr: ObjectAddress) -> bool {
    DROP_TARGETS.with(|t| {
        t.borrow()
            .iter()
            .any(|x| x.classid == addr.classid && x.objid == addr.objid)
    })
}

/// The `pg_depend` rows of objects depending on `target` (on a column of
/// it, for a whole relation), minus those whose dependent no longer
/// exists — which are forgotten.
fn dependents_of(interp: &mut PgCatalog, target: ObjectAddress) -> Vec<(ObjectAddress, DepType)> {
    let rows: Vec<(ObjectAddress, DepType)> = interp
        .pg_depend
        .iter()
        .filter(|d| {
            d.refclassid == target.classid
                && d.refobjid == target.objid
                && (target.objsubid == 0 || d.refobjsubid == target.objsubid)
                && !matches!(d.deptype, DepType::Extension | DepType::Pin)
        })
        .map(|d| {
            (
                ObjectAddress {
                    classid: d.classid,
                    objid: d.objid,
                    objsubid: d.objsubid,
                },
                d.deptype,
            )
        })
        .filter(|(dep, _)| (dep.classid, dep.objid) != (target.classid, target.objid))
        .chain(implicit_array(interp, target).map(|a| (a, DepType::Internal)))
        .collect();
    let mut live = Vec::new();
    for (dep, deptype) in rows {
        if exists(interp, dep) {
            if !live.iter().any(|(d, _)| *d == dep) {
                live.push((dep, deptype));
            }
        } else {
            forget_dependencies_of(interp, dep);
        }
    }
    live
}

/// `findDependentObjects` / `reportDependentObjects` for a DROP of
/// `target` (described as `target_desc`): without CASCADE, an object that
/// depends on it normally blocks the DROP — unless the same DROP names it;
/// with CASCADE it is dropped first, recursively. Automatic and internal
/// dependents always go along.
pub(crate) fn drop_dependents(
    interp: &mut PgCatalog,
    target: ObjectAddress,
    target_desc: &str,
    cascade: bool,
) -> Result<(), super::DdlError> {
    drop_dependents_reporting(interp, target, target_desc, target_desc, cascade)
}

/// `performMultipleDeletions`' RESTRICT check over `targets`: every
/// dependent of the deleted objects that isn't one of them (or going with
/// one automatically or internally), as `(dependent, object it depends on)`.
/// Targets are checked in the given order; one blocker per target, as
/// `findDependentObjects` stops at the first.
pub(crate) fn multiple_deletion_blockers(
    interp: &mut PgCatalog,
    targets: &[ObjectAddress],
) -> Vec<(ObjectAddress, ObjectAddress)> {
    with_drop_targets(targets.to_vec(), || {
        let mut blockers = Vec::new();
        for &target in targets {
            if !object_exists(interp, target) {
                continue;
            }
            if let Some(blocker) = find_blocker(interp, target)
                && !blockers.contains(&blocker)
            {
                blockers.push(blocker);
            }
        }
        blockers
    })
}

/// [`drop_dependents`] of `target`, a member of the object a DROP names
/// (`dropped_desc`, e.g. its extension): the error names that object, its
/// detail the member the dependent depends on.
pub(crate) fn drop_member_dependents(
    interp: &mut PgCatalog,
    member: ObjectAddress,
    dropped_desc: &str,
    cascade: bool,
) -> Result<(), super::DdlError> {
    let member_desc = describe(interp, member);
    drop_dependents_reporting(interp, member, dropped_desc, &member_desc, cascade)
}

fn drop_dependents_reporting(
    interp: &mut PgCatalog,
    target: ObjectAddress,
    target_desc: &str,
    detail_desc: &str,
    cascade: bool,
) -> Result<(), super::DdlError> {
    let dependents: Vec<(ObjectAddress, DepType)> = dependents_of(interp, target)
        .into_iter()
        .filter(|(d, _)| !in_progress(*d))
        .collect();
    if !cascade && let Some((blocker, via)) = find_blocker(interp, target) {
        let via_desc = if via == target {
            detail_desc.to_owned()
        } else {
            describe(interp, via)
        };
        return Err(super::DdlError::DependencyError(format!(
            "cannot drop {target_desc} because other objects depend on it ({} depends on \
             {via_desc})",
            describe_dependent(interp, blocker)
        )));
    }
    while_deleting(target, || {
        for (dependent, _) in dependents {
            if is_drop_target(dependent) || in_progress(dependent) || !exists(interp, dependent) {
                continue;
            }
            delete_object(interp, dependent)?;
        }
        Ok(())
    })
}

/// findDependentObjects / reportDependentObjects without CASCADE: an
/// object the DROP of `target` would take along — its dependents,
/// recursively (a family's operator class's index) — that depends
/// normally on one of them, and isn't reached automatically or internally
/// too (a column's default on the column's owned sequence) nor dropped by
/// the same command; with the object it depends on.
fn find_blocker(
    interp: &mut PgCatalog,
    target: ObjectAddress,
) -> Option<(ObjectAddress, ObjectAddress)> {
    // Every object reached, whether some path reaches it automatically or
    // internally, and the first object it depends on normally.
    let mut reached: Vec<(ObjectAddress, bool, Option<ObjectAddress>)> = vec![(target, true, None)];
    let mut at = 0;
    while at < reached.len() {
        let from = reached[at].0;
        at += 1;
        let dependents: Vec<(ObjectAddress, DepType)> = dependents_of(interp, from)
            .into_iter()
            // A relation's row type is part of it: what depends on the
            // type depends on the relation (it goes when the relation's
            // pg_type row does, see drop_relation_by_oid).
            .chain(row_type_of(interp, from).map(|t| (t, DepType::Internal)))
            .filter(|(d, _)| !in_progress(*d))
            .collect();
        for (d, deptype) in dependents {
            // An object that belongs to what is dropped (automatically or
            // internally — a table's policies, triggers and rules) goes
            // with it, whatever else of it it depends on normally; so does
            // one the same DROP names, and what belongs to it in turn (a
            // range type's multirange type's constructors).
            let owned = deptype != DepType::Normal
                || is_drop_target(d)
                || belongs_to_drop_target(interp, d)
                || belongs_to_owner_relation(interp, from, d)
                || (from.objsubid == 0
                    && interp.pg_depend.iter().any(|row| {
                        row.classid == d.classid
                            && row.objid == d.objid
                            && row.refclassid == from.classid
                            && row.refobjid == from.objid
                            && row.refobjsubid == 0
                            && matches!(row.deptype, DepType::Auto | DepType::Internal)
                    }));
            match reached.iter_mut().find(|(r, ..)| *r == d) {
                Some((_, silent, via)) => {
                    *silent |= owned;
                    if !owned && via.is_none() {
                        *via = Some(from);
                    }
                }
                None => reached.push((d, owned, (!owned).then_some(from))),
            }
        }
    }
    reached
        .into_iter()
        .find_map(|(d, silent, via)| via.filter(|_| !silent).map(|via| (d, via)))
}

/// Whether `d` belongs (automatically or internally) to another object the
/// same DROP deletes — a DROP EXTENSION's member domain owning a CHECK
/// constraint that calls a member function: reached from that target too,
/// it goes with it (findDependentObjects over all of
/// performMultipleDeletions' targets).
fn belongs_to_drop_target(interp: &PgCatalog, d: ObjectAddress) -> bool {
    let owned_by_target = interp.pg_depend.iter().any(|row| {
        row.classid == d.classid
            && row.objid == d.objid
            && matches!(row.deptype, DepType::Auto | DepType::Internal)
            && is_drop_target(ObjectAddress {
                classid: row.refclassid,
                objid: row.refobjid,
                objsubid: 0,
            })
    });
    // A domain's constraints, which the analyzer keeps with the domain
    // rather than as their automatic dependency on its type.
    owned_by_target
        || (d.classid == PG_CONSTRAINT_RELID
            && interp.domain_constraints.iter().any(|(typid, cs)| {
                cs.iter().any(|c| c.oid == d.objid)
                    && is_drop_target(ObjectAddress::new(PG_TYPE_RELID, typid.into_nonzero(), 0))
            }))
}

/// Whether `d` — an index or a constraint — belongs to the relation
/// `from` is the row type of (or that row type's array type). The analyzer
/// keeps that ownership in `pg_index` / `pg_constraint` rather than as the
/// automatic dependency on the relation PG records (index_create,
/// CreateConstraintEntry), so it goes with the relation even when it
/// names the relation's row type (`'tt'::regtype`).
fn belongs_to_owner_relation(interp: &PgCatalog, from: ObjectAddress, d: ObjectAddress) -> bool {
    let mut owner = from;
    while owner.classid == PG_TYPE_RELID {
        match implied_owner(interp, owner) {
            Some(next) => owner = next,
            None => return false,
        }
    }
    if owner.classid != PG_CLASS_RELID || owner == from {
        return false;
    }
    let Some(relid) = PgClassOid::new(owner.objid.get()) else {
        return false;
    };
    if d.classid == PG_CLASS_RELID {
        return PgClassOid::new(d.objid.get())
            .and_then(|index| interp.pg_index.get(&index))
            .is_some_and(|i| i.indrelid == relid);
    }
    d.classid == PG_CONSTRAINT_RELID
        && crate::oid::PgConstraintOid::new(d.objid.get())
            .and_then(|c| interp.pg_constraint.get(&c))
            .is_some_and(|c| c.conrelid == relid)
}

/// `IsPinnedObject`: the objects below [`FIRST_UNPINNED_OBJECT_ID`], the
/// core of the system — except the `public` schema, which may be dropped.
pub(crate) fn is_pinned(addr: ObjectAddress) -> bool {
    const PG_PUBLIC_NAMESPACE: u32 = 2200;
    addr.objid.get() < FIRST_UNPINNED_OBJECT_ID
        && !(addr.classid == crate::pg_catalog::PG_NAMESPACE_RELID
            && addr.objid.get() == PG_PUBLIC_NAMESPACE)
}

/// `findDependentObjects`' first checks for a DROP of `target`, before
/// anything that depends on it: a pinned object can't be dropped at all,
/// and an object that is part of another one (an identity column's
/// sequence, an extension's member, a range type's constructor) can only
/// go with it.
pub(crate) fn check_not_owned(
    interp: &PgCatalog,
    target: ObjectAddress,
    target_desc: &str,
) -> Result<(), super::DdlError> {
    if is_pinned(target) {
        return Err(super::DdlError::DependencyError(format!(
            "cannot drop {target_desc} because it is required by the database system"
        )));
    }
    let current_extension = current_extension(interp);
    let owner = interp
        .pg_depend
        .iter()
        .find(|d| {
            d.classid == target.classid
                && d.objid == target.objid
                && match d.deptype {
                    DepType::Internal => true,
                    DepType::Extension => {
                        !(d.refclassid == crate::pg_catalog::PG_EXTENSION_RELID
                            && Some(d.refobjid) == current_extension)
                    }
                    _ => false,
                }
        })
        .map(|owner| ObjectAddress {
            classid: owner.refclassid,
            objid: owner.refobjid,
            objsubid: owner.refobjsubid,
        })
        .or_else(|| implied_owner(interp, target));
    let Some(owner_addr) = owner else {
        return Ok(());
    };
    if is_drop_target(owner_addr) {
        return Ok(());
    }
    let owner_desc = if owner_addr.classid == crate::pg_catalog::PG_EXTENSION_RELID {
        crate::oid::PgExtensionOid::new(owner_addr.objid.get())
            .and_then(|e| interp.pg_extension.get(&e))
            .map(|e| format!("extension {}", e.extname))
            .unwrap_or_else(|| "extension".into())
    } else {
        describe(interp, owner_addr)
    };
    Err(super::DdlError::DependencyError(format!(
        "cannot drop {target_desc} because {owner_desc} requires it (You can drop {owner_desc} \
         instead.)"
    )))
}

/// The extension whose scripts are running, which may drop its own members
/// (findDependentObjects ignores a DEPENDENCY_EXTENSION on
/// CurrentExtensionObject): an upgrade script replacing a function.
fn current_extension(interp: &PgCatalog) -> Option<PgGenericOid> {
    interp
        .installing_extension
        .as_deref()
        .and_then(|name| interp.extension_by_name.get(name))
        .map(|e| PgGenericOid::from_nonzero(e.into_nonzero()))
}

/// The extension `addr` is a member of (DEPENDENCY_EXTENSION) — created by
/// its script or added with ALTER EXTENSION ADD — unless it is the one
/// being installed, or the DROP running now deletes it already.
pub(crate) fn owning_extension(
    interp: &PgCatalog,
    addr: ObjectAddress,
) -> Option<crate::oid::PgExtensionOid> {
    let current = current_extension(interp);
    interp
        .pg_depend
        .iter()
        .find(|d| {
            d.classid == addr.classid
                && d.objid == addr.objid
                && d.deptype == DepType::Extension
                && d.refclassid == crate::pg_catalog::PG_EXTENSION_RELID
                && Some(d.refobjid) != current
        })
        .and_then(|d| crate::oid::PgExtensionOid::new(d.refobjid.get()))
        .filter(|&ext| {
            let ext =
                ObjectAddress::new(crate::pg_catalog::PG_EXTENSION_RELID, ext.into_nonzero(), 0);
            !is_drop_target(ext) && !in_progress(ext)
        })
}

/// `extension name`, getObjectDescription's words for extension `ext`.
pub(crate) fn describe_extension(interp: &PgCatalog, ext: crate::oid::PgExtensionOid) -> String {
    interp
        .pg_extension
        .get(&ext)
        .map(|e| format!("extension {}", e.extname))
        .unwrap_or_else(|| "extension".into())
}

/// The owner `GenerateTypeDependencies` records for a type
/// (DEPENDENCY_INTERNAL), which the analyzer keeps in `pg_type` itself
/// rather than in `pg_depend`: a table's, view's or other relation's row
/// type is part of the relation (not a standalone composite type, whose
/// relation is part of it instead), and an implicit array type — the one
/// its element's `typarray` names — is part of its element type.
fn implied_owner(interp: &PgCatalog, target: ObjectAddress) -> Option<ObjectAddress> {
    if target.classid != PG_TYPE_RELID {
        return None;
    }
    let typ = interp.pg_type.get(&PgTypeOid::new(target.objid.get())?)?;
    if let Some(relid) = typ.typrelid
        && interp
            .pg_class
            .get(&relid)
            .is_some_and(|c| c.relkind != RelKind::CompositeType)
    {
        return Some(ObjectAddress::relation(relid));
    }
    let elem = typ.typelem?;
    (interp.pg_type.get(&elem)?.typarray == Some(typ.oid)).then(|| ObjectAddress::type_(elem))
}

/// Drop `addr` as a dependent of something a DROP ... CASCADE removes,
/// with what depends on it in turn.
pub(crate) fn cascade_delete(
    interp: &mut PgCatalog,
    addr: ObjectAddress,
) -> Result<(), super::DdlError> {
    delete_object(interp, addr)
}

/// The row type of relation `target`, unless it is a standalone composite
/// type (whose relation is part of the type instead).
fn row_type_of(interp: &PgCatalog, target: ObjectAddress) -> Option<ObjectAddress> {
    if target.classid != PG_CLASS_RELID || target.objsubid != 0 {
        return None;
    }
    let class = interp.pg_class.get(&PgClassOid::new(target.objid.get())?)?;
    if class.relkind == RelKind::CompositeType {
        return None;
    }
    class.reltype.map(ObjectAddress::type_)
}

/// The implicit array type of type `target` — part of it
/// (GenerateTypeDependencies' DEPENDENCY_INTERNAL), which the analyzer
/// reads off `pg_type` rather than `pg_depend` (see [`implied_owner`]).
fn implicit_array(interp: &PgCatalog, target: ObjectAddress) -> Option<ObjectAddress> {
    if target.classid != PG_TYPE_RELID || target.objsubid != 0 {
        return None;
    }
    let elem = PgTypeOid::new(target.objid.get())?;
    let array = interp.pg_type.get(&elem)?.typarray?;
    (interp.pg_type.get(&array)?.typelem == Some(elem)).then(|| ObjectAddress::type_(array))
}

/// Drop one dependent object in a cascade (`deleteOneObject`), after what
/// depends on it in turn.
fn delete_object(interp: &mut PgCatalog, addr: ObjectAddress) -> Result<(), super::DdlError> {
    while_deleting(addr, || delete_object_now(interp, addr))
}

fn delete_object_now(interp: &mut PgCatalog, addr: ObjectAddress) -> Result<(), super::DdlError> {
    // findDependentObjects: a cascade reaching an extension's member deletes
    // the whole extension instead (its owning object), with what depends on
    // any of its members.
    if let Some(ext) = owning_extension(interp, addr) {
        let ext_addr =
            ObjectAddress::new(crate::pg_catalog::PG_EXTENSION_RELID, ext.into_nonzero(), 0);
        return while_deleting(ext_addr, || {
            super::drop::drop_extension_oid(interp, ext, true)
        });
    }
    let desc = describe(interp, addr);
    drop_dependents(interp, addr, &desc, true)?;
    let oid = addr.objid.get();
    match addr.classid {
        c if c == PG_PROC_RELID => {
            if let Some(proc) = PgProcOid::new(oid) {
                let views = super::views::find_views_depending_on_function(interp, proc);
                super::views::drop_views(interp, &views);
                interp.remove_pg_proc(proc);
            }
        }
        c if c == PG_OPERATOR_RELID => {
            if let Some(op) = PgOperatorOid::new(oid) {
                super::operators::remove_operator(interp, op);
            }
        }
        c if c == PG_CAST_RELID => {
            if let Some(cast) = PgCastOid::new(oid) {
                interp.remove_pg_cast(cast);
            }
        }
        c if c == crate::pg_catalog::PG_LANGUAGE_RELID => {
            if let Some(language) = crate::oid::PgLanguageOid::new(oid) {
                super::languages::delete_language(interp, language);
            }
        }
        c if c == PG_TYPE_RELID => {
            if let Some(t) = PgTypeOid::new(oid) {
                super::drop::drop_type_cascade(interp, t);
            }
        }
        c if c == crate::pg_catalog::PG_COLLATION_RELID => {
            if let Some(coll) = crate::oid::PgCollationOid::new(oid) {
                super::collations::drop_collation_oid(interp, coll, true)?;
            }
        }
        c if c == PG_CLASS_RELID => {
            let Some(relid) = PgClassOid::new(oid) else {
                return Ok(());
            };
            if addr.objsubid > 0 {
                drop_column_dependent(interp, relid, addr.objsubid);
            } else {
                match interp.pg_class.get(&relid).map(|c| c.relkind) {
                    Some(RelKind::View | RelKind::MaterializedView) => {
                        super::views::drop_views(interp, &[relid]);
                    }
                    Some(RelKind::Index | RelKind::PartitionedIndex) => {
                        // Its partitions' indexes are part of it
                        // (DEPENDENCY_PARTITION_PRI) and go first.
                        let mut children: Vec<PgClassOid> = interp
                            .index_parents
                            .iter()
                            .filter(|&(_, &parent)| parent == relid)
                            .map(|(&child, _)| child)
                            .collect();
                        children.sort();
                        for child in children {
                            delete_object(interp, ObjectAddress::relation(child))?;
                        }
                        let table = interp.pg_index.get(&relid).map(|i| i.indrelid);
                        let name = interp.pg_class.get(&relid).map(|c| c.relname.clone());
                        interp.remove_pg_index(relid);
                        interp.remove_pg_class(relid);
                        if let (Some(table), Some(name)) = (table, name) {
                            interp
                                .pg_constraint
                                .retain(|_, c| !(c.conrelid == table && c.conname == name));
                        }
                    }
                    _ => {
                        // Its inheritance children and partitions go along
                        // (a partition is part of its parent; a child
                        // depends on it).
                        for child in super::tables::inherit::children_of(interp, relid) {
                            delete_object(interp, ObjectAddress::relation(child))?;
                        }
                        super::drop::drop_relation_by_oid(interp, relid);
                    }
                }
            }
        }
        c if c == PG_CONSTRAINT_RELID
            && crate::oid::PgConstraintOid::new(oid)
                .is_some_and(|o| interp.pg_constraint.contains_key(&o)) =>
        {
            if let Some(con) = crate::oid::PgConstraintOid::new(oid) {
                interp.pg_constraint.remove(&con);
            }
        }
        _ => {
            if let Some(object) = named_object_at(interp, addr) {
                delete_named(interp, &object);
            }
        }
    }
    interp.remove_dependencies_of(addr.classid, addr.objid);
    Ok(())
}

/// A dependent column-level object: a generated column goes, a column
/// default is removed (the column stays).
fn drop_column_dependent(interp: &mut PgCatalog, relid: PgClassOid, attnum: i16) {
    let generated = interp
        .attributes_of(relid)
        .iter()
        .any(|a| a.attnum == attnum && a.attgenerated.is_some());
    interp.attr_default_types.remove(&(relid, attnum));
    interp.attr_default_exprs.remove(&(relid, attnum));
    interp.acls.forget_column(relid, attnum);
    super::defaults::forget_default_dependencies(interp, relid, attnum);
    if generated {
        interp.generated_refs.remove(&(relid, attnum));
        super::statistics::drop_column_statistics(interp, relid, attnum);
        // A cascade drops with CASCADE: nothing can refuse it.
        let _ = super::sequences::drop_sequences_owned_by_column(interp, relid, attnum);
        if let Some(attrs) = interp.pg_attribute.get_mut(&relid) {
            attrs.retain(|a| a.attnum != attnum);
        }
    } else if let Some(attrs) = interp.pg_attribute.get_mut(&relid)
        && let Some(a) = attrs.iter_mut().find(|a| a.attnum == attnum)
    {
        a.atthasdef = false;
    }
}

fn delete_named(interp: &mut PgCatalog, object: &NamedObject) {
    match object {
        NamedObject::Policy { relid, name } => {
            interp
                .column_deps
                .policy_quals
                .remove(&(*relid, name.clone()));
            if let Some(p) = interp.policies.get_mut(relid) {
                p.retain(|n| &n.name != name);
            }
        }
        NamedObject::Rule { relid, name } => {
            if let Some(r) = interp.rules.get_mut(relid) {
                r.retain(|r| &r.name != name);
            }
        }
        // A partition's clones of the trigger go with it
        // (DEPENDENCY_PARTITION_PRI).
        NamedObject::Trigger { relid, name } => {
            super::triggers::remove_with_clones(interp, *relid, name);
        }
        NamedObject::DomainConstraint { typid, name } => {
            if let Some(c) = interp.domain_constraints.get_mut(typid) {
                c.retain(|c| &c.name != name);
            }
        }
        NamedObject::PublicationRel { publication, relid } => {
            for p in &mut interp.publications {
                if &p.name == publication {
                    p.forget_relation(*relid);
                }
            }
        }
        // Its hard members go with it.
        NamedObject::Opclass {
            name,
            namespace,
            method,
        } => {
            if let Some(addr) = named_address_of(interp, object) {
                super::opfamily_members::forget_owner(interp, addr);
            }
            interp.pg_opclass.retain(|c| {
                !(&c.opcname == name && c.opcnamespace == *namespace && &c.opcmethod == method)
            });
        }
        // Its operators go with it.
        NamedObject::Opfamily {
            name,
            namespace,
            method,
        } => {
            if let Some(addr) = named_address_of(interp, object) {
                super::opfamily_members::forget_owner(interp, addr);
            }
            if let Some(family) =
                super::opfamily_members::FamilyKey::of(interp, name, *namespace, method)
            {
                super::opfamily_members::forget_family(interp, &family);
            }
            interp.pg_opfamily.retain(|f| {
                !(&f.opfname == name && f.opfnamespace == *namespace && &f.opfmethod == method)
            });
            interp.pg_amop.retain(|o| {
                !(&o.amopfamily == name
                    && o.amopfamilynamespace == *namespace
                    && &o.amopmethod == method)
            });
        }
        NamedObject::TsObject {
            kind,
            name,
            namespace,
        } => interp
            .pg_ts_objects
            .retain(|o| !(&o.kind == kind && &o.name == name && o.namespace == *namespace)),
        NamedObject::AccessMethod { name } => {
            interp.pg_am.retain(|a| &a.amname != name);
            interp.access_method_oids.remove(name);
        }
        NamedObject::ForeignDataWrapper { name } => interp.foreign_data.forget_wrapper(name),
        NamedObject::Statistics { name, namespace } => interp
            .statistics
            .retain(|s| !(&s.name == name && s.namespace == *namespace)),
        NamedObject::Transform { typ, lang } => interp
            .transforms
            .retain(|(t, l, _)| !(t == typ && l == lang)),
    }
}

/// DROP EXTENSION: remove a member the analyzer keeps by name.
pub(crate) fn delete_member(interp: &mut PgCatalog, classid: PgClassOid, objid: PgGenericOid) {
    if classid == crate::pg_catalog::PG_LANGUAGE_RELID
        && let Some(language) = crate::oid::PgLanguageOid::new(objid.get())
    {
        super::languages::delete_language(interp, language);
        return;
    }
    if let Some(object) =
        named_object_at(interp, ObjectAddress::new(classid, objid.into_nonzero(), 0))
    {
        delete_named(interp, &object);
    }
    interp.remove_dependencies_of(classid, objid);
    interp.remove_dependencies_on(classid, objid);
}

/// The objects the analyzer keeps in collections of their own, as named
/// now: what an extension's scripts may create besides `pg_class`,
/// `pg_proc`, ... rows (a transform, `bool_plperl`'s, too).
pub(crate) fn named_objects(interp: &PgCatalog) -> Vec<NamedObject> {
    let mut objects: Vec<NamedObject> = interp
        .pg_opfamily
        .iter()
        .map(|f| NamedObject::Opfamily {
            name: f.opfname.clone(),
            namespace: f.opfnamespace,
            method: f.opfmethod.clone(),
        })
        .collect();
    objects.extend(interp.pg_opclass.iter().map(|c| NamedObject::Opclass {
        name: c.opcname.clone(),
        namespace: c.opcnamespace,
        method: c.opcmethod.clone(),
    }));
    objects.extend(interp.pg_ts_objects.iter().map(|o| NamedObject::TsObject {
        kind: o.kind.clone(),
        name: o.name.clone(),
        namespace: o.namespace,
    }));
    objects.extend(
        interp
            .access_method_oids
            .keys()
            .map(|name| NamedObject::AccessMethod { name: name.clone() }),
    );
    objects.extend(
        interp
            .foreign_data
            .wrapper_names()
            .map(|name| NamedObject::ForeignDataWrapper { name }),
    );
    objects.extend(
        interp
            .transforms
            .iter()
            .map(|(typ, lang, _)| NamedObject::Transform {
                typ: *typ,
                lang: lang.clone(),
            }),
    );
    objects
}

/// An extension's new objects the analyzer keeps in collections of their
/// own (operator families and classes, text search objects, access
/// methods, foreign-data wrappers): those whose identity wasn't among
/// `before`, as addresses for its membership rows.
pub(crate) fn extension_named_members(
    interp: &PgCatalog,
    before: &std::collections::HashSet<ObjectAddress>,
) -> Vec<ObjectAddress> {
    named_objects(interp)
        .iter()
        .filter_map(|o| named_address_of(interp, o))
        .filter(|a| !before.contains(a))
        .collect()
}

/// The identities of [`named_objects`], to diff against
/// [`extension_named_members`].
pub(crate) fn named_object_addresses(
    interp: &PgCatalog,
) -> std::collections::HashSet<ObjectAddress> {
    named_objects(interp)
        .iter()
        .filter_map(|o| named_address_of(interp, o))
        .collect()
}

/// index_create: an index depends on each key column's operator class,
/// named or its type's default (`indclass`; a built-in class is pinned).
/// Replaces what it recorded before, so every place that builds or
/// rebuilds an index — CREATE INDEX, constraint indexes, LIKE copies,
/// partition clones, ALTER COLUMN TYPE — calls this once `indclass` is
/// final (see [`PgCatalog::insert_pg_index`]).
pub(crate) fn record_index_opclasses(interp: &mut PgCatalog, index: PgClassOid) {
    let index_oid = PgGenericOid::from_nonzero(index.into_nonzero());
    interp.pg_depend.retain(|d| {
        !(d.classid == PG_CLASS_RELID
            && d.objid == index_oid
            && d.refclassid == PG_OPCLASS_RELID
            && d.deptype == DepType::Normal)
    });
    let classes: Vec<crate::oid::PgOpclassOid> = interp
        .pg_index
        .get(&index)
        .map(|i| i.indclass.iter().flatten().copied().collect())
        .unwrap_or_default();
    let mut refs = Vec::new();
    for class in classes {
        if let Some(c) = interp.pg_opclass.iter().find(|c| c.oid == class) {
            let named = Reference::Named(NamedObject::Opclass {
                name: c.opcname.clone(),
                namespace: c.opcnamespace,
                method: c.opcmethod.clone(),
            });
            if !refs.contains(&named) {
                refs.push(named);
            }
        }
    }
    record_references(
        interp,
        ObjectAddress::relation(index),
        &refs,
        DepType::Normal,
    );
}

/// ALTER TABLE / TYPE ... DROP COLUMN / ATTRIBUTE: what depends on the
/// column (SQL function bodies, rules, policies, triggers, views over a
/// composite's field, ...) needs CASCADE (`ATExecDropColumn` →
/// `performDeletion`).
pub(crate) fn drop_column_dependents(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    attnum: i16,
    cascade: bool,
) -> Result<(), super::DdlError> {
    let addr = ObjectAddress::column(relid, attnum);
    let desc = describe(interp, addr);
    drop_dependents(interp, addr, &desc, cascade)
}

// ─── Recording what stored expressions refer to ────────────────────────────

/// What expression `expr` refers to, analyzed over the columns of relation
/// `relid` (when given). An expression that no longer analyzes refers to
/// nothing the analyzer can tell.
pub(crate) fn expression_references(
    interp: &PgCatalog,
    expr: Option<&typedpg_pg_query::ast::Node>,
    relid: Option<PgClassOid>,
) -> Vec<Reference> {
    expression_references_as(interp, expr, relid, None, None)
}

/// [`expression_references`] of a trigger's WHEN condition, over its
/// relation's row as `old` and `new`, coerced to boolean.
pub(crate) fn trigger_when_references(
    interp: &PgCatalog,
    expr: Option<&typedpg_pg_query::ast::Node>,
    relid: PgClassOid,
) -> Vec<Reference> {
    expression_references_as(
        interp,
        expr,
        Some(relid),
        Some(crate::pg_catalog::oid::BOOL),
        Some(&["old", "new"]),
    )
}

/// [`expression_references`] of an expression coerced to `target`
/// (COERCION_ASSIGNMENT) as it is stored: an untyped literal becomes a
/// constant of `target`, another type reaches it through its cast
/// function, or as a relabeling to it (coerce_to_target_type).
fn expression_references_as(
    interp: &PgCatalog,
    expr: Option<&typedpg_pg_query::ast::Node>,
    relid: Option<PgClassOid>,
    target: Option<crate::oid::PgTypeOid>,
    aliases: Option<&[&str]>,
) -> Vec<Reference> {
    let mut scope = crate::scope::Scope::default();
    if let Some(relid) = relid
        && let Some(class) = interp.pg_class.get(&relid)
    {
        let schema = interp
            .namespace_name(class.relnamespace)
            .unwrap_or_default();
        let attrs = interp.attributes_of(relid).to_vec();
        let own = [class.relname.as_str()];
        for alias in aliases.unwrap_or(&own) {
            scope.add_dml_target(
                interp,
                alias,
                crate::qualified_name::QualifiedName::new(schema, &class.relname),
                &attrs,
            );
        }
    }
    // A column reference reads the relation's column whatever relation name
    // qualifies it (a stored expression written before a rename).
    // (Not over NEW and OLD, which name the relation.)
    let over_row = relid.filter(|_| aliases.is_none());
    let own_row = over_row.and_then(|rel| super::stored_exprs::over_own_row(interp, rel, expr));
    let expr = if over_row.is_some() {
        own_row.as_ref()
    } else {
        expr
    };
    let null_ctx = crate::nullability::NullabilityContext::default();
    let mut params = crate::param_collector::ParamCollector::default();
    let (_, refs) = collect(|| {
        let goal = target.map_or(
            crate::expr::TypeGoal::NONE,
            crate::expr::TypeGoal::assignment,
        );
        let result = crate::expr::infer_expr(
            expr,
            crate::expr::Ctx::new(&scope, &null_ctx, interp),
            &mut params,
            goal,
        );
        if let (Ok(r), Some(target)) = (&result, target) {
            note_coercion(interp, r.type_oid, target);
        }
    });
    refs
}

/// The coercion of a value of type `from` to type `to` (coerce_type): a
/// cast function is a `FuncExpr` of it, a binary-coercible or I/O
/// conversion a node of the result type, a domain a `CoerceToDomain` —
/// what a stored expression depends on (find_expr_references_walker).
pub(crate) fn note_coercion(
    interp: &PgCatalog,
    from: crate::oid::PgTypeOid,
    to: crate::oid::PgTypeOid,
) {
    use crate::pg_catalog::oid;
    if from == to || from == oid::UNKNOWN || to == oid::UNKNOWN {
        return;
    }
    let key = (interp.unwrap_domain(from), interp.unwrap_domain(to));
    let castfunc = interp
        .cast_by_pair
        .get(&key)
        .and_then(|c| interp.pg_cast.get(c))
        .and_then(|c| c.castfunc);
    if let Some(f) = castfunc {
        note(ObjectAddress::proc(f));
    }
    let to_domain = interp
        .pg_type
        .get(&to)
        .is_some_and(|t| t.typtype == crate::pg_catalog::TypType::Domain);
    if castfunc.is_none() || to_domain {
        note(ObjectAddress::type_(to));
    }
}

/// What an expression stored as a value of type `target` (a column or
/// domain default, a generation expression) refers to: an untyped literal
/// is coerced to `target` (coerce_type → stringTypeDatum), so a reg* one
/// becomes a constant naming its object.
pub(crate) fn coerced_expression_references(
    interp: &PgCatalog,
    expr: Option<&typedpg_pg_query::ast::Node>,
    relid: Option<PgClassOid>,
    target: Option<crate::oid::PgTypeOid>,
) -> Vec<Reference> {
    use typedpg_pg_query::ast;
    let mut refs = expression_references_as(interp, expr, relid, target, None);
    if let Some(target) = target
        && let Some(ast::Node::AConst(ac)) = expr
        && !ac.isnull
        && let Some(ast::AConstValue::String(sv)) = &ac.val
    {
        let (_, literal) =
            collect(|| crate::literal_input::validate_with_typmod(&sv.sval, target, None, interp));
        refs.extend(literal);
    }
    refs
}

/// What an object's stored expressions say about types, for
/// find_composite_type_dependencies (PostgreSQL 18.7): the types they refer
/// to (CheckTypeDependencyInExpr) and those they produce (exprType) — for a
/// routine's parameter defaults and inline body, a domain's default, an
/// index's expressions and predicate, a partition key's expressions and an
/// extended statistics object's expressions.
#[derive(Clone, Debug, Default)]
pub(crate) struct ExprTypeUse {
    pub(crate) refers: Vec<crate::oid::PgTypeOid>,
    pub(crate) results: Vec<crate::oid::PgTypeOid>,
}

/// The types `refs` name.
pub(crate) fn type_references(refs: &[Reference]) -> Vec<crate::oid::PgTypeOid> {
    let mut types: Vec<crate::oid::PgTypeOid> = refs
        .iter()
        .filter_map(|r| match r {
            Reference::Object(a) if a.classid == crate::pg_catalog::PG_TYPE_RELID => {
                crate::oid::PgTypeOid::new(a.objid.get())
            }
            _ => None,
        })
        .collect();
    types.sort();
    types.dedup();
    types
}

/// Remember what `addr`'s stored expressions say about types.
pub(crate) fn note_expr_type_use(interp: &mut PgCatalog, addr: ObjectAddress, use_: ExprTypeUse) {
    interp.expr_type_uses.insert(addr, use_);
}

/// What an untyped literal coerced to `target` (a parameter's or a
/// domain's default) refers to: coerce_type makes it a constant of the
/// target's base type, wrapped in a CoerceToDomain for each domain over it.
pub(crate) fn literal_coercion_references(
    interp: &PgCatalog,
    expr: Option<&typedpg_pg_query::ast::Node>,
    target: crate::oid::PgTypeOid,
) -> Vec<Reference> {
    use typedpg_pg_query::ast;
    let literal = matches!(
        expr,
        Some(ast::Node::AConst(ac)) if !ac.isnull && matches!(ac.val, Some(ast::AConstValue::String(_)))
    );
    let mut refs = Vec::new();
    let mut t = Some(target);
    while literal && let Some(oid) = t {
        refs.push(Reference::Object(ObjectAddress::type_(oid)));
        t = interp.pg_type.get(&oid).and_then(|ty| ty.typbasetype);
    }
    refs
}

/// The types `exprs` produce over relation `relid`'s row (those the
/// analyzer can type).
fn result_types(
    interp: &PgCatalog,
    exprs: &[Option<&typedpg_pg_query::ast::Node>],
    relid: PgClassOid,
) -> Vec<crate::oid::PgTypeOid> {
    exprs
        .iter()
        .filter_map(|e| super::volatile::infer_over_relation(interp, relid, *e, None)?.ok())
        .map(|t| t.type_oid)
        .filter(|t| *t != crate::pg_catalog::oid::UNKNOWN)
        .collect()
}

/// `recordDependencyOnSingleRelExpr`: `depender` depends on what `exprs`
/// refer to — normally, except for the columns of its own relation
/// `relid`, which it depends on automatically (it goes with them) — and,
/// since PostgreSQL 18.7, on the types they produce (`results`).
fn record_expressions(
    interp: &mut PgCatalog,
    depender: ObjectAddress,
    exprs: &[Option<&typedpg_pg_query::ast::Node>],
    relid: Option<PgClassOid>,
    results: &[crate::oid::PgTypeOid],
) {
    record_coerced_expressions(interp, depender, exprs, relid, None, results);
}

/// [`record_expressions`], for expressions stored as values of type
/// `target` (see [`coerced_expression_references`]).
fn record_coerced_expressions(
    interp: &mut PgCatalog,
    depender: ObjectAddress,
    exprs: &[Option<&typedpg_pg_query::ast::Node>],
    relid: Option<PgClassOid>,
    target: Option<crate::oid::PgTypeOid>,
    results: &[crate::oid::PgTypeOid],
) {
    let refs: Vec<Reference> = exprs
        .iter()
        .flat_map(|e| coerced_expression_references(interp, *e, relid, target))
        .chain(
            results
                .iter()
                .map(|t| Reference::Object(ObjectAddress::type_(*t))),
        )
        .collect();
    let own = |r: &Reference| match r {
        Reference::Column(rel, _) => Some(*rel) == relid,
        Reference::Object(a) => {
            a.classid == PG_CLASS_RELID && relid.is_some_and(|rel| rel.get() == a.objid.get())
        }
        Reference::Named(_) => false,
    };
    let (own_refs, other_refs): (Vec<Reference>, Vec<Reference>) = refs.into_iter().partition(own);
    record_references(interp, depender, &other_refs, DepType::Normal);
    // The relation itself is implied; only its columns are recorded.
    let own_columns: Vec<Reference> = own_refs
        .into_iter()
        .filter(|r| matches!(r, Reference::Column(..)))
        .collect();
    record_references(interp, depender, &own_columns, DepType::Auto);
}

/// A CHECK constraint (`check_defs`) depends on what its expression
/// refers to beyond its own table (StoreRelCheck → recordDependencyOnExpr).
pub(crate) fn record_check_constraint(interp: &mut PgCatalog, oid: crate::oid::PgConstraintOid) {
    let Some(relid) = interp.pg_constraint.get(&oid).map(|c| c.conrelid) else {
        return;
    };
    let Some(super::tables::check_inherit::StoredExpr::Written(expr)) =
        interp.check_defs.get(&oid).map(|d| d.expr.clone())
    else {
        return;
    };
    let addr = ObjectAddress::new(PG_CONSTRAINT_RELID, oid.into_nonzero(), 0);
    forget_dependencies_of(interp, addr);
    // Coerced to boolean (coerce_to_boolean: a cast function it runs is
    // part of it); its result, boolean, is pinned.
    record_coerced_expressions(
        interp,
        addr,
        &[(*expr).as_ref()],
        Some(relid),
        Some(crate::pg_catalog::oid::BOOL),
        &[],
    );
}

/// A column default or generation expression (`attr_default_exprs`)
/// depends on what it refers to (StoreAttrDefault).
pub(crate) fn record_column_expression(interp: &mut PgCatalog, relid: PgClassOid, attnum: i16) {
    let Some(super::tables::check_inherit::StoredExpr::Written(expr)) =
        interp.attr_default_exprs.get(&(relid, attnum)).cloned()
    else {
        return;
    };
    let target = interp
        .attributes_of(relid)
        .iter()
        .find(|a| a.attnum == attnum)
        .map(|a| a.atttypid);
    // Cooked to the column's type, which it produces.
    let results: Vec<crate::oid::PgTypeOid> = target.into_iter().collect();
    record_coerced_expressions(
        interp,
        ObjectAddress::column(relid, attnum),
        &[(*expr).as_ref()],
        Some(relid),
        target,
        &results,
    );
}

/// A partitioned table depends on what its key expressions refer to
/// (StorePartitionKey → recordDependencyOnSingleRelExpr); the columns of
/// its own it reads are guarded by ATExecDropColumn.
pub(crate) fn record_partition_key_expressions(
    interp: &mut PgCatalog,
    relid: PgClassOid,
    exprs: &[Option<&typedpg_pg_query::ast::Node>],
) {
    let results = result_types(interp, exprs, relid);
    let refers = type_references(
        &exprs
            .iter()
            .flat_map(|e| expression_references(interp, *e, Some(relid)))
            .collect::<Vec<_>>(),
    );
    record_expressions(
        interp,
        ObjectAddress::relation(relid),
        exprs,
        Some(relid),
        &results,
    );
    note_expr_type_use(
        interp,
        ObjectAddress::relation(relid),
        ExprTypeUse { refers, results },
    );
}

/// An index depends on what its expressions and predicate refer to
/// (index_create → recordDependencyOnSingleRelExpr).
pub(crate) fn record_index_expressions(interp: &mut PgCatalog, index: PgClassOid) {
    // What it recorded before (a rebuilt index's), but its operator
    // classes (record_index_opclasses) and extension marks.
    let index_obj = PgGenericOid::from_nonzero(index.into_nonzero());
    interp.pg_depend.retain(|d| {
        !(d.classid == PG_CLASS_RELID
            && d.objid == index_obj
            && d.objsubid == 0
            && d.refclassid != PG_OPCLASS_RELID
            && matches!(d.deptype, DepType::Normal | DepType::Auto))
    });
    let Some(row) = interp.pg_index.get(&index) else {
        return;
    };
    let relid = row.indrelid;
    let key_exprs: Vec<Option<typedpg_pg_query::ast::Node>> =
        row.indexprs.iter().map(|e| e.ast.clone()).collect();
    let exprs: Vec<Option<typedpg_pg_query::ast::Node>> = key_exprs
        .iter()
        .cloned()
        .chain(row.indpred.iter().map(|e| e.ast.clone()))
        .collect();
    let refs: Vec<Option<&typedpg_pg_query::ast::Node>> =
        exprs.iter().map(Option::as_ref).collect();
    // The key expressions produce the index's column types (the predicate
    // a boolean, pinned).
    let results = result_types(
        interp,
        &key_exprs.iter().map(Option::as_ref).collect::<Vec<_>>(),
        relid,
    );
    let refers = type_references(
        &refs
            .iter()
            .flat_map(|e| expression_references(interp, *e, Some(relid)))
            .collect::<Vec<_>>(),
    );
    record_expressions(
        interp,
        ObjectAddress::relation(index),
        &refs,
        Some(relid),
        &results,
    );
    note_expr_type_use(
        interp,
        ObjectAddress::relation(index),
        ExprTypeUse { refers, results },
    );
}

/// A named object (a rule, a trigger, ...) depends on `refs`.
pub(crate) fn record_named(
    interp: &mut PgCatalog,
    object: NamedObject,
    refs: &[Reference],
) -> Result<(), super::DdlError> {
    let addr = named_object(interp, object)?;
    record_references(interp, addr, refs, DepType::Normal);
    Ok(())
}

/// A publication's table depends on the columns of its column list and on
/// what its row filter refers to (publication_add_relation).
pub(crate) fn record_publication_rel(
    interp: &mut PgCatalog,
    publication: &str,
    relid: PgClassOid,
    table: &typedpg_pg_query::ast::PublicationTable,
) -> Result<(), super::DdlError> {
    let mut refs: Vec<Reference> = table
        .columns
        .iter()
        .filter_map(|n| super::util::node_string(n.as_ref()))
        .map(|c| Reference::Column(relid, c.to_owned()))
        .collect();
    if table.where_clause.is_some() {
        // The stored row filter has its virtual generated columns expanded
        // (publication_add_relation: expand_generated_columns_in_expr): it
        // refers to what their expressions do, not to them.
        for reference in expression_references(interp, table.where_clause.as_ref(), Some(relid)) {
            let generation = match &reference {
                Reference::Column(rel, name) if *rel == relid => interp
                    .attribute_by_name(relid, name)
                    .filter(|a| a.attgenerated == Some(crate::pg_catalog::AttGenerated::Virtual))
                    .and_then(|a| interp.attr_default_exprs.get(&(relid, a.attnum)))
                    .and_then(|e| match e {
                        super::tables::check_inherit::StoredExpr::Written(expr) => {
                            Some((**expr).clone())
                        }
                        _ => None,
                    }),
                _ => None,
            };
            match generation {
                Some(expr) => {
                    refs.extend(expression_references(interp, expr.as_ref(), Some(relid)));
                }
                None => refs.push(reference),
            }
        }
    }
    let addr = named_object(
        interp,
        NamedObject::PublicationRel {
            publication: publication.to_owned(),
            relid,
        },
    )?;
    // The table itself is an automatic dependency: dropping the table drops
    // its membership, whatever the columns the membership names.
    record(
        interp,
        addr,
        [ObjectAddress::relation(relid)],
        DepType::Auto,
    );
    // The table's own columns matter here (unlike a table's expressions).
    record_references(interp, addr, &refs, DepType::Normal);
    Ok(())
}

/// `ALTER … [NO] DEPENDS ON EXTENSION` (ExecAlterObjectDependsStmt): mark
/// `object` as depending on `extension` automatically
/// (DEPENDENCY_AUTO_EXTENSION) — a DROP EXTENSION takes it along — once;
/// or remove that mark.
pub(crate) fn set_auto_extension_dependency(
    interp: &mut PgCatalog,
    object: ObjectAddress,
    extension: crate::oid::PgExtensionOid,
    remove: bool,
) {
    let ext = PgGenericOid::from_nonzero(extension.into_nonzero());
    let is_mark = |d: &PgDepend| {
        d.classid == object.classid
            && d.objid == object.objid
            && d.refclassid == crate::pg_catalog::PG_EXTENSION_RELID
            && d.refobjid == ext
            && d.deptype == DepType::AutoExtension
    };
    if remove {
        interp.pg_depend.retain(|d| !is_mark(d));
    } else if !interp.pg_depend.iter().any(is_mark) {
        interp.add_dependency(PgDepend {
            classid: object.classid,
            objid: object.objid,
            objsubid: 0,
            refclassid: crate::pg_catalog::PG_EXTENSION_RELID,
            refobjid: ext,
            refobjsubid: 0,
            deptype: DepType::AutoExtension,
        });
    }
}

/// Drop every DEPENDS ON EXTENSION mark of `object` — what replacing it
/// with a new one does (an index ALTER COLUMN TYPE rebuilds).
pub(crate) fn forget_auto_extension_marks(interp: &mut PgCatalog, object: ObjectAddress) {
    interp.pg_depend.retain(|d| {
        !(d.classid == object.classid
            && d.objid == object.objid
            && d.deptype == DepType::AutoExtension)
    });
}

/// The objects marked as depending on `extension` automatically
/// (DEPENDENCY_AUTO_EXTENSION), which a DROP EXTENSION takes along.
pub(crate) fn auto_extension_dependents(
    interp: &PgCatalog,
    extension: crate::oid::PgExtensionOid,
) -> Vec<ObjectAddress> {
    let mut out: Vec<ObjectAddress> = Vec::new();
    for d in interp.pg_depend.iter() {
        if d.refclassid == crate::pg_catalog::PG_EXTENSION_RELID
            && d.refobjid.get() == extension.get()
            && d.deptype == DepType::AutoExtension
        {
            let addr = ObjectAddress {
                classid: d.classid,
                objid: d.objid,
                objsubid: 0,
            };
            if exists(interp, addr) && !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out
}

/// DROP EXTENSION's check of an object marked as depending on it
/// automatically, which goes along: what depends on the object normally
/// blocks the DROP without CASCADE (and goes with it with CASCADE) — as
/// does the constraint an index is part of (which, as the index's owner,
/// takes over its dependency on the extension); a partition's clone of a
/// trigger, or its index attached to the parent's, is part of its
/// parent's, which blocks it whatever the CASCADE (unless the parent goes
/// too).
pub(crate) fn check_auto_extension_dependent(
    interp: &mut PgCatalog,
    object: ObjectAddress,
    extension_desc: &str,
    cascade: bool,
) -> Result<(), super::DdlError> {
    let blocked = |dependent: String, on: String| {
        Err(super::DdlError::DependencyError(format!(
            "cannot drop {extension_desc} because other objects depend on it ({dependent} \
             depends on {on})"
        )))
    };
    if object.classid == PG_TRIGGER_RELID
        && let Some((relid, trigger)) = interp.triggers.iter().find_map(|(relid, ts)| {
            ts.iter()
                .find(|t| t.oid == object.objid)
                .map(|t| (*relid, t.clone()))
        })
        && let Some(parent) = trigger.parent
    {
        let parent_trigger = interp
            .triggers
            .get(&parent)
            .and_then(|ts| ts.iter().find(|t| t.name == trigger.name))
            .map(|t| ObjectAddress::new(PG_TRIGGER_RELID, t.oid.into_nonzero(), 0));
        if !parent_trigger.is_some_and(is_drop_target) {
            let name = &trigger.name;
            let table = relation_display_name(interp, relid);
            let parent_table = relation_display_name(interp, parent);
            return Err(super::DdlError::DependencyError(format!(
                "cannot drop trigger {name} on table {table} because trigger {name} on table \
                 {parent_table} requires it (You can drop trigger {name} on table \
                 {parent_table} instead.)"
            )));
        }
    }
    // So is a partition's index attached to its parent's.
    if object.classid == PG_CLASS_RELID
        && let Some(index) = PgClassOid::new(object.objid.get())
        && let Some(&parent) = interp.index_parents.get(&index)
        && !is_drop_target(ObjectAddress::relation(parent))
    {
        let name = relation_display_name(interp, index);
        let parent_name = relation_display_name(interp, parent);
        return Err(super::DdlError::DependencyError(format!(
            "cannot drop index {name} because index {parent_name} requires it (You can drop \
             index {parent_name} instead.)"
        )));
    }
    if cascade {
        return drop_member_dependents(interp, object, extension_desc, cascade);
    }
    if object.classid == PG_CLASS_RELID
        && let Some(relid) = PgClassOid::new(object.objid.get())
        && let Some(table) = interp.pg_index.get(&relid).map(|i| i.indrelid)
        && let Some(name) = interp.pg_class.get(&relid).map(|c| c.relname.clone())
        && let Some(con) = interp.pg_constraint.values().find(|c| {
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
        let con_desc = describe(
            interp,
            ObjectAddress::new(PG_CONSTRAINT_RELID, con.oid.into_nonzero(), 0),
        );
        return blocked(con_desc, extension_desc.to_owned());
    }
    // A routine's triggers, event triggers and views, which the analyzer
    // tracks outside pg_depend.
    if object.classid == PG_PROC_RELID
        && let Some(proc) = PgProcOid::new(object.objid.get())
    {
        let proc_desc = describe(interp, object);
        for (relid, name) in super::triggers::triggers_using_function(interp, proc) {
            let trigger = interp
                .triggers
                .get(&relid)
                .and_then(|ts| ts.iter().find(|t| t.name == name))
                .map(|t| ObjectAddress::new(PG_TRIGGER_RELID, t.oid.into_nonzero(), 0));
            if !trigger.is_some_and(is_drop_target) {
                let table = relation_display_name(interp, relid);
                return blocked(format!("trigger {name} on table {table}"), proc_desc);
            }
        }
        if let Some(name) = super::event_triggers::event_triggers_using(interp, proc).first() {
            return blocked(format!("event trigger {name}"), proc_desc);
        }
        if let Some(&view) = super::views::find_views_depending_on_function(interp, proc)
            .iter()
            .find(|&&v| !is_drop_target(ObjectAddress::relation(v)))
        {
            return blocked(describe(interp, ObjectAddress::relation(view)), proc_desc);
        }
    }
    drop_member_dependents(interp, object, extension_desc, cascade)
}

/// Delete an object a DROP EXTENSION takes along, with what depends on it
/// (a routine's triggers and event triggers too).
pub(crate) fn delete_auto_extension_dependent(
    interp: &mut PgCatalog,
    object: ObjectAddress,
) -> Result<(), super::DdlError> {
    if !exists(interp, object) {
        return Ok(());
    }
    if object.classid == PG_PROC_RELID
        && let Some(proc) = PgProcOid::new(object.objid.get())
    {
        for (relid, name) in super::triggers::triggers_using_function(interp, proc) {
            if let Some(ts) = interp.triggers.get_mut(&relid) {
                let dropped = ts.iter().find(|t| t.name == name).map(|t| t.oid);
                ts.retain(|t| t.name != name);
                if let Some(oid) = dropped {
                    interp.remove_dependencies_of(PG_TRIGGER_RELID, oid);
                }
                super::triggers::prune_trigger_constraints(interp, relid);
            }
        }
        interp.event_triggers.retain(|(_, f)| *f != proc);
    }
    delete_object(interp, object)
}
