//! In-memory mirror of PostgreSQL's `pg_catalog` schema.
//!
//! Each table here corresponds 1:1 to a real `pg_catalog` table — same name,
//! same column names (literal PG identifiers like `typname`, `relkind`,
//! `prokind`, …), same FK semantics. Schemas are referenced by OID through
//! `pg_namespace`; views' SELECT ASTs and extension membership are tracked
//! through `pg_class.relviewdef` and `pg_depend` rather than ad-hoc fields on
//! the schema entries.
//!
//! On top of the tables, [`PgCatalog`] keeps a handful of name-keyed
//! HashMap indexes that are rebuilt from the rows in [`PgCatalog::from_seed`]
//! and kept in sync by the DDL handlers via the `insert_pg_*` /
//! `remove_pg_*` helpers.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::ddl::DdlError;
use crate::error::AnalyzeError;
use crate::lexer::lex;
use crate::oid::{
    PgCastOid, PgClassOid, PgCollationOid, PgConstraintOid, PgExtensionOid, PgGenericOid,
    PgLanguageOid, PgNamespaceOid, PgOperatorOid, PgProcOid, PgRewriteOid, PgTypeOid,
};
use crate::resolve::{
    AnalyzedQuery, analyze_static, build_spread_sample_sql, check_spread_positions, fuse,
};
use crate::seed::load_seed;

// ─── Built-in type OIDs ────────────────────────────────────────────────────
//
// Stable OIDs PG hard-codes for builtin types. Used by the analyzer to drive
// coercion, operator resolution, and pseudo-type detection.

pub(crate) mod oid {
    use crate::oid::PgTypeOid;

    pub const BOOL: PgTypeOid = PgTypeOid::from_raw(16);
    pub const BYTEA: PgTypeOid = PgTypeOid::from_raw(17);
    pub const NAME: PgTypeOid = PgTypeOid::from_raw(19);
    pub const INT8: PgTypeOid = PgTypeOid::from_raw(20);
    pub const INT2: PgTypeOid = PgTypeOid::from_raw(21);
    pub const INT2VECTOR: PgTypeOid = PgTypeOid::from_raw(22);
    pub const INT4: PgTypeOid = PgTypeOid::from_raw(23);
    pub const TEXT: PgTypeOid = PgTypeOid::from_raw(25);
    pub const OID: PgTypeOid = PgTypeOid::from_raw(26);
    pub const TID: PgTypeOid = PgTypeOid::from_raw(27);
    pub const XID: PgTypeOid = PgTypeOid::from_raw(28);
    pub const CID: PgTypeOid = PgTypeOid::from_raw(29);
    pub const OIDVECTOR: PgTypeOid = PgTypeOid::from_raw(30);
    pub const POINT: PgTypeOid = PgTypeOid::from_raw(600);
    pub const LSEG: PgTypeOid = PgTypeOid::from_raw(601);
    pub const PATH: PgTypeOid = PgTypeOid::from_raw(602);
    pub const BOX: PgTypeOid = PgTypeOid::from_raw(603);
    pub const POLYGON: PgTypeOid = PgTypeOid::from_raw(604);
    pub const LINE: PgTypeOid = PgTypeOid::from_raw(628);
    pub const CIRCLE: PgTypeOid = PgTypeOid::from_raw(718);
    pub const MONEY: PgTypeOid = PgTypeOid::from_raw(790);
    pub const INT2ARRAY: PgTypeOid = PgTypeOid::from_raw(1005);
    pub const TEXTARRAY: PgTypeOid = PgTypeOid::from_raw(1009);
    pub const OIDARRAY: PgTypeOid = PgTypeOid::from_raw(1028);
    pub const ACLITEM: PgTypeOid = PgTypeOid::from_raw(1033);
    pub const XML: PgTypeOid = PgTypeOid::from_raw(142);
    pub const FLOAT4: PgTypeOid = PgTypeOid::from_raw(700);
    pub const FLOAT8: PgTypeOid = PgTypeOid::from_raw(701);
    pub const UNKNOWN: PgTypeOid = PgTypeOid::from_raw(705);
    pub const ANY: PgTypeOid = PgTypeOid::from_raw(2276);
    pub const BPCHAR: PgTypeOid = PgTypeOid::from_raw(1042);
    pub const VARCHAR: PgTypeOid = PgTypeOid::from_raw(1043);
    pub const DATE: PgTypeOid = PgTypeOid::from_raw(1082);
    pub const TIME: PgTypeOid = PgTypeOid::from_raw(1083);
    pub const TIMESTAMP: PgTypeOid = PgTypeOid::from_raw(1114);
    pub const TIMESTAMPTZ: PgTypeOid = PgTypeOid::from_raw(1184);
    pub const TIMETZ: PgTypeOid = PgTypeOid::from_raw(1266);
    pub const INTERVAL: PgTypeOid = PgTypeOid::from_raw(1186);
    pub const NUMERIC: PgTypeOid = PgTypeOid::from_raw(1700);
    pub const UUID: PgTypeOid = PgTypeOid::from_raw(2950);
    pub const PG_LSN: PgTypeOid = PgTypeOid::from_raw(3220);
    pub const JSONB: PgTypeOid = PgTypeOid::from_raw(3802);
    pub const JSONB_ARRAY: PgTypeOid = PgTypeOid::from_raw(3807);
    pub const RECORD: PgTypeOid = PgTypeOid::from_raw(2249);
    /// `record[]` (`_record`): an array of anonymous records.
    pub const RECORD_ARRAY: PgTypeOid = PgTypeOid::from_raw(2287);
    pub const VOID: PgTypeOid = PgTypeOid::from_raw(2278);
}

/// PG's hidden system columns, present on every table/view. Negative attnums
/// match PG's `pg_attribute` convention. Excluded from `SELECT *` expansion
/// and from "did you mean" suggestions, but resolvable when named explicitly.
pub const SYSTEM_COLUMNS: &[(&str, PgTypeOid, i16)] = &[
    ("tableoid", oid::OID, -6),
    ("cmax", oid::CID, -5),
    ("xmax", oid::XID, -4),
    ("cmin", oid::CID, -3),
    ("xmin", oid::XID, -2),
    ("ctid", oid::TID, -1),
];

// ─── Catalog table OIDs ────────────────────────────────────────────────────
//
// Stable OIDs PG hard-codes for the catalog tables themselves. Used as
// `classid` / `refclassid` in `pg_depend` rows so that, e.g., a view's
// dependency on a table reads as `classid = PG_CLASS_RELID, objid = view_oid,
// refclassid = PG_CLASS_RELID, refobjid = table_oid`.

pub const PG_NAMESPACE_RELID: PgClassOid = PgClassOid::from_raw(2615);
pub const PG_TYPE_RELID: PgClassOid = PgClassOid::from_raw(1247);
pub const PG_CLASS_RELID: PgClassOid = PgClassOid::from_raw(1259);
pub const PG_PROC_RELID: PgClassOid = PgClassOid::from_raw(1255);
pub const PG_OPERATOR_RELID: PgClassOid = PgClassOid::from_raw(2617);
pub const PG_CAST_RELID: PgClassOid = PgClassOid::from_raw(2605);
pub const PG_EXTENSION_RELID: PgClassOid = PgClassOid::from_raw(3079);
pub const PG_LANGUAGE_RELID: PgClassOid = PgClassOid::from_raw(2612);
pub const PG_COLLATION_RELID: PgClassOid = PgClassOid::from_raw(3456);

/// The OIDs initdb gives the built-in languages (pg_language.dat).
pub const INTERNAL_LANGUAGE: PgLanguageOid = PgLanguageOid::from_raw(12);
pub const C_LANGUAGE: PgLanguageOid = PgLanguageOid::from_raw(13);
pub const SQL_LANGUAGE: PgLanguageOid = PgLanguageOid::from_raw(14);

mod lint_access;
pub use lint_access::{LintForeignKey, LintForeignKeyOptions, ValueLimit};
mod shared;
pub use shared::Shared;
pub(crate) mod pg_query_catalog;
mod rows;
pub use rows::*;

// ─── Seed (on-disk shape) ──────────────────────────────────────────────────

/// On-disk shape of `seed.json`. Each catalog table is a flat `Vec<Row>`
/// ordered by OID (or by `(attrelid, attnum)` for `pg_attribute`, by
/// `(enumtypid, enumsortorder)` for `pg_enum`, by `(classid, objid)` for
/// `pg_depend`). `serde_json` round-trips this directly — no `BTreeMap`
/// re-ordering needed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PgCatalogSeed {
    #[serde(default)]
    pub pg_namespace: Vec<PgNamespace>,
    #[serde(default)]
    pub pg_type: Vec<PgType>,
    #[serde(default)]
    pub pg_enum: Vec<PgEnum>,
    #[serde(default)]
    pub pg_range: Vec<PgRange>,
    #[serde(default)]
    pub pg_class: Vec<PgClass>,
    #[serde(default)]
    pub pg_attribute: Vec<PgAttribute>,
    #[serde(default)]
    pub pg_proc: Vec<PgProc>,
    #[serde(default)]
    pub pg_aggregate: Vec<PgAggregate>,
    #[serde(default)]
    pub pg_operator: Vec<PgOperator>,
    #[serde(default)]
    pub pg_cast: Vec<PgCast>,
    #[serde(default)]
    pub pg_extension: Vec<PgExtension>,
    #[serde(default)]
    pub pg_depend: Vec<PgDepend>,
    #[serde(default)]
    pub pg_inherits: Vec<PgInherits>,
    #[serde(default)]
    pub pg_constraint: Vec<PgConstraint>,
    #[serde(default)]
    pub pg_index: Vec<PgIndex>,
    #[serde(default)]
    pub pg_rewrite: Vec<PgRewrite>,
    #[serde(default)]
    pub pg_collation: Vec<PgCollation>,
    /// The server's `search_path` setting, as `SHOW search_path` prints it
    /// (`"$user", public` on a stock server).
    #[serde(default = "default_search_path")]
    pub search_path: String,
    /// `pg_get_functiondef` of every `LANGUAGE sql` function, so the ones
    /// PG would inline (`inline_function`) count by their body — e.g. the
    /// STABLE `textanycat` behind `text || anynonarray`.
    #[serde(default)]
    pub sql_function_defs: Vec<(PgProcOid, String)>,
    #[serde(default)]
    pub pg_am: Vec<PgAm>,
    #[serde(default)]
    pub pg_opfamily: Vec<PgOpfamily>,
    #[serde(default)]
    pub pg_opclass: Vec<PgOpclass>,
    #[serde(default)]
    pub pg_amop: Vec<PgAmop>,
    #[serde(default)]
    pub pg_settings: Vec<PgSetting>,
    #[serde(default)]
    pub pg_ts_objects: Vec<PgTsObject>,
    #[serde(default)]
    pub pg_ts_config_map: Vec<PgTsConfigMap>,
    #[serde(default)]
    pub pg_conversion: Vec<PgConversion>,
    #[serde(default)]
    pub pg_language: Vec<PgLanguage>,
    /// The non-NULL ACLs of the built-in objects (`pg_acl`): only the ones
    /// whose ACL differs from `acldefault` are listed. See [`SeedAcl`].
    #[serde(default)]
    pub pg_acl: Vec<SeedAcl>,
}

// ─── In-memory catalog ─────────────────────────────────────────────────────

/// Mutable in-memory PostgreSQL catalog.
///
/// Starts from the embedded PG19 seed and evolves by applying DDL via
/// [`PgCatalog::apply_sql`]. Each catalog table is stored as a HashMap keyed
/// by primary OID (or by FK in the case of `pg_attribute`/`pg_enum`/
/// `pg_range`); name-keyed indexes are rebuilt at construction time and kept
/// in sync by the DDL handlers via the `insert_pg_*` / `remove_pg_*` helpers
/// in the construction impl block below.
#[derive(Clone)]
pub struct PgCatalog {
    // ── Catalog tables ──
    pub(crate) pg_namespace: Shared<HashMap<PgNamespaceOid, PgNamespace>>,
    pub(crate) pg_type: Shared<HashMap<PgTypeOid, PgType>>,
    pub(crate) pg_class: Shared<HashMap<PgClassOid, PgClass>>,
    pub(crate) pg_proc: Shared<HashMap<PgProcOid, PgProc>>,
    pub(crate) pg_aggregate: Shared<HashMap<PgProcOid, PgAggregate>>,
    pub(crate) pg_operator: Shared<HashMap<PgOperatorOid, PgOperator>>,
    pub(crate) pg_cast: Shared<HashMap<PgCastOid, PgCast>>,
    pub(crate) pg_extension: Shared<HashMap<PgExtensionOid, PgExtension>>,
    /// Keyed by `attrelid`; vec ordered by `attnum`.
    pub(crate) pg_attribute: Shared<HashMap<PgClassOid, Vec<PgAttribute>>>,
    /// Keyed by `enumtypid`; vec ordered by `enumsortorder`.
    pub(crate) pg_enum: Shared<HashMap<PgTypeOid, Vec<PgEnum>>>,
    /// Keyed by `rngtypid`.
    pub(crate) pg_range: Shared<HashMap<PgTypeOid, PgRange>>,
    pub(crate) pg_depend: Shared<Vec<PgDepend>>,
    pub(crate) pg_inherits: Shared<Vec<PgInherits>>,
    pub(crate) pg_constraint: Shared<HashMap<PgConstraintOid, PgConstraint>>,
    /// Keyed by `indexrelid` (the index's `pg_class.oid`).
    pub(crate) pg_index: Shared<HashMap<PgClassOid, PgIndex>>,
    pg_rewrite: Shared<HashMap<PgRewriteOid, PgRewrite>>,
    pub(crate) pg_collation: Shared<HashMap<PgCollationOid, PgCollation>>,
    pub(crate) pg_am: Shared<Vec<PgAm>>,
    pub(crate) pg_opfamily: Shared<Vec<PgOpfamily>>,
    pub(crate) pg_opclass: Shared<Vec<PgOpclass>>,
    pub(crate) pg_amop: Shared<Vec<PgAmop>>,
    pub(crate) pg_settings: Shared<Vec<PgSetting>>,
    pub(crate) pg_ts_objects: Shared<Vec<PgTsObject>>,
    /// The seeded configurations' mappings. One a migration changes, or
    /// creates, is in [`Self::ts_definitions`] instead.
    pub(crate) pg_ts_config_map: Shared<Vec<PgTsConfigMap>>,
    pub(crate) pg_language: Shared<HashMap<PgLanguageOid, PgLanguage>>,
    /// Parsers, templates and options of the text search objects migrations
    /// create.
    pub(crate) ts_definitions: crate::ddl::text_search::TsDefinitions,
    /// Tablespaces, subscriptions and large objects migrations create.
    pub(crate) cluster_objects: crate::ddl::cluster::ClusterObjects,
    /// Transforms (`pg_transform`) migrations create: `(type, language)`.
    pub(crate) transforms: Shared<Vec<(PgTypeOid, String, crate::oid::PgGenericOid)>>,

    // ── Name-keyed indexes (built by `from_seed`, maintained by DDL) ──
    pub(crate) namespace_by_name: Shared<HashMap<String, PgNamespaceOid>>,
    /// `(typnamespace, typname) -> typoid`.
    pub(crate) type_by_qname: Shared<HashMap<(PgNamespaceOid, String), PgTypeOid>>,
    /// `(relnamespace, relname) -> classoid`.
    pub(crate) class_by_qname: Shared<HashMap<(PgNamespaceOid, String), PgClassOid>>,
    /// `(pronamespace, proname) -> [procoid]` (overloads).
    pub(crate) proc_by_qname: Shared<HashMap<(PgNamespaceOid, String), Vec<PgProcOid>>>,
    /// `(oprnamespace, oprname) -> [opoid]` (overloads).
    pub(crate) operator_by_qname: Shared<HashMap<(PgNamespaceOid, String), Vec<PgOperatorOid>>>,
    /// `(castsource, casttarget) -> castoid`.
    pub(crate) cast_by_pair: Shared<HashMap<(PgTypeOid, PgTypeOid), PgCastOid>>,
    pub(crate) extension_by_name: Shared<HashMap<String, PgExtensionOid>>,
    /// `(collnamespace, collname) -> collation_oid`. Walked by analyzer
    /// when validating `COLLATE "x"` decorations.
    pub(crate) collation_by_qname: Shared<HashMap<(PgNamespaceOid, String), PgCollationOid>>,

    // ── Session state (non-PG) ──
    /// Namespace OIDs in search order (analog of PG's `search_path` GUC).
    pub(crate) search_path: Vec<PgNamespaceOid>,
    /// Textual `search_path` settings behind [`Self::search_path`], which is
    /// re-derived from them whenever they or the set of schemas change —
    /// PG keeps the GUC as a list of names and resolves it lazily, so a path
    /// may name a schema that is only created later.
    pub(crate) search_path_guc: crate::ddl::session::SearchPathGuc,
    /// `SET ROLE` / `SET SESSION AUTHORIZATION` of the migrations' session.
    pub(crate) session_identity: crate::ddl::session::SessionIdentity,
    /// Named constraints of user domains (PG keeps them in `pg_constraint`
    /// with `contypid` set): what `ALTER DOMAIN ... DROP CONSTRAINT name`
    /// resolves against. The domain's effective NOT NULL lives in
    /// `pg_type.typnotnull`.
    /// Domains with a DEFAULT (other than a bare NULL): a column of one
    /// (or of a domain over one) without a DEFAULT of its own takes it.
    pub(crate) domain_defaults: Shared<std::collections::HashSet<PgTypeOid>>,
    /// Each domain's DEFAULT expression as written (what its dependencies
    /// were recorded for): used to fold the code the planner drops before
    /// charging its functions.
    pub(crate) domain_default_exprs:
        Shared<HashMap<PgTypeOid, crate::ddl::tables::check_inherit::StoredExpr>>,
    /// The sequence functions each domain DEFAULT runs, resolved when the
    /// domain was created: the privileges they need.
    pub(crate) domain_default_sequence_perms:
        Shared<HashMap<PgTypeOid, Vec<crate::privileges::SequencePrivileges>>>,
    pub(crate) domain_constraints:
        Shared<HashMap<PgTypeOid, Vec<crate::ddl::types::DomainConstraint>>>,
    /// Type of each column DEFAULT expression as `strip_implicit_coercions`
    /// sees it (the expression's own type, before the coercion to the
    /// column type that `cookDefault` adds) — what ALTER COLUMN TYPE
    /// re-coerces (PG keeps the expression in `pg_attrdef`).
    pub(crate) attr_default_types: Shared<HashMap<(PgClassOid, i16), PgTypeOid>>,
    /// Canonical text of each column DEFAULT / generation expression —
    /// what MergeAttributes compares when several parents give a column a
    /// default (PG compares the cooked `pg_attrdef` trees).
    pub(crate) attr_default_exprs:
        Shared<HashMap<(PgClassOid, i16), crate::ddl::tables::check_inherit::StoredExpr>>,
    /// The columns each generation expression reads, by the generated
    /// column (PG records them as `pg_depend` rows of the column's
    /// `pg_attrdef` entry): DROP COLUMN of such a column needs CASCADE and
    /// takes the generated column along; ALTER COLUMN TYPE of it is refused.
    pub(crate) generated_refs: Shared<HashMap<(PgClassOid, i16), Vec<i16>>>,
    /// The `check_function_bodies` GUC (pg_dump output turns it off).
    pub(crate) check_function_bodies: crate::ddl::session::BoolGuc,
    /// The `allow_system_table_mods` GUC: a superuser may then run DDL on
    /// a system catalog.
    pub(crate) allow_system_table_mods: crate::ddl::session::BoolGuc,
    /// The `row_security` GUC of the migrations' session (pg_dump output
    /// sets it off). The application's sessions don't inherit it — their
    /// value comes from `ALTER ROLE` / `ALTER DATABASE` (`Roles::row_security`);
    /// it only feeds `ALTER ROLE ... SET row_security FROM CURRENT`.
    pub(crate) row_security_guc: crate::ddl::session::BoolGuc,
    /// `ALTER DATABASE ... SET row_security`: the database's new sessions.
    pub(crate) database_row_security: Option<bool>,
    /// Whether the session's `TimeZone` is UTC — a zone with the one fixed
    /// offset 0 (pg_get_timezone_offset), which makes timestamp <->
    /// timestamptz a relabeling for ALTER COLUMN TYPE
    /// (TimestampTimestampTzRequiresRewrite). A migration's session starts
    /// with the server's TimeZone, which the analyzer can't know: it is
    /// taken as UTC (the default of the official images and of most hosted
    /// servers, and the pg_sanity mirror's), until a `SET TIME ZONE` /
    /// `SET timezone` / `set_config('TimeZone', ...)` says otherwise.
    pub(crate) timezone_utc: crate::ddl::session::BoolGuc,
    /// `TimeZone`.
    pub(crate) timezone: crate::ddl::session::Guc<crate::ddl::session::TimeZone>,
    /// `DateStyle`: how dates print, and the field order numeric dates
    /// are read in (`ISO, MDY` is the server's default and the mirror's).
    /// `None`: not known here.
    pub(crate) datestyle: crate::ddl::session::Guc<
        Option<(
            typedpg_pg_query::eval::DateStyle,
            typedpg_pg_query::eval::DateOrder,
        )>,
    >,
    /// `IntervalStyle`. `None`: not known here.
    pub(crate) intervalstyle:
        crate::ddl::session::Guc<Option<typedpg_pg_query::eval::IntervalStyle>>,
    /// `extra_float_digits`. `None`: not known here.
    pub(crate) float_digits: crate::ddl::session::Guc<Option<i32>>,
    /// Whether `bytea_output` is `escape`. `None`: not known here.
    pub(crate) bytea_escape: crate::ddl::session::Guc<Option<bool>>,
    /// The custom (placeholder, `prefix.name`) settings the migrations'
    /// session set, for `current_setting` in a body the analyzer runs.
    pub(crate) custom_settings: crate::ddl::session::CustomSettings,
    /// The migration set `constraint_exclusion` or `plan_cache_mode`: the
    /// planner may then prove more relations empty, or plan an EXECUTE
    /// generically, than the defaults the plan-time checks assume.
    pub(crate) planner_settings_changed: bool,
    /// The single expression of each inlinable `LANGUAGE sql` function
    /// (`SELECT expr` / `RETURN expr`, as `inline_function` requires),
    /// which PG substitutes for the call before checking an index or
    /// generation expression's mutability.
    pub(crate) inline_sql_bodies: Shared<HashMap<PgProcOid, Option<typedpg_pg_query::ast::Node>>>,
    /// Routines with SET items (`SET search_path = …`): their body's names
    /// resolve under settings of their own, so a call isn't read as its
    /// body ([`crate::expr::inline`]).
    pub(crate) procs_with_config: Shared<std::collections::HashSet<PgProcOid>>,
    /// What the bodies of the routines the migrations create run with
    /// (language, `SECURITY DEFINER`, `SET search_path`, source), for the
    /// privilege check of a statement that calls them or fires them as
    /// triggers. Seeded routines aren't listed: their bodies are the
    /// bootstrap superuser's.
    pub(crate) routine_bodies: Shared<HashMap<PgProcOid, crate::ddl::functions::RoutineBody>>,
    /// What each inlinable body resolves to (see
    /// [`crate::expr::inline::body_trust`]), worked out when first needed —
    /// with every routine it calls there, whatever order they were created
    /// in — and forgotten after each DDL statement.
    pub(crate) inline_body_trust:
        Shared<HashMap<PgProcOid, std::sync::OnceLock<Option<crate::nonnull::TrustedNodes>>>>,
    /// Each relation's CHECK constraints as read (see
    /// [`crate::nonnull::checks::RelationChecks::of`]), forgotten after each
    /// DDL statement.
    /// Types whose parameters are never infinite: the code generator binds
    /// them from values that can't be (a JS `Date`), see
    /// [`PgCatalog::assume_finite_parameters`].
    pub(crate) finite_param_types: std::collections::HashSet<PgTypeOid>,
    /// Which simplifications [`PgCatalog::analyze`] applies (see
    /// [`PgCatalog::set_simplify_options`]).
    pub(crate) simplify_options: crate::simplify::SimplifyOptions,
    pub(crate) relation_checks: std::sync::Arc<
        std::sync::Mutex<HashMap<PgClassOid, Option<crate::nonnull::checks::RelationChecks>>>,
    >,
    /// The functions the parameter DEFAULT expressions of each routine
    /// created by the migrations run (PG expands them into a call that
    /// leaves the parameters out). Built-in routines aren't listed.
    pub(crate) proc_default_procs: Shared<HashMap<PgProcOid, Vec<PgProcOid>>>,
    /// Each routine's defaulted parameters and what inserting their default
    /// runs (see [`crate::ddl::functions::RoutineDefault`]).
    pub(crate) routine_defaults:
        Shared<HashMap<PgProcOid, Vec<crate::ddl::functions::RoutineDefault>>>,
    /// Base types the migrations created with a `TYPMOD_IN` function (the
    /// built-in ones' are modeled in [`crate::typmod`]).
    pub(crate) types_with_typmodin: Shared<std::collections::HashSet<PgTypeOid>>,
    /// What objects' stored expressions say about types (see
    /// [`crate::ddl::depend::ExprTypeUse`]).
    pub(crate) expr_type_uses:
        Shared<HashMap<crate::ddl::depend::ObjectAddress, crate::ddl::depend::ExprTypeUse>>,
    /// Seeded `pg_get_functiondef` sources behind `inline_sql_bodies`,
    /// kept so `to_seed` round-trips them.
    sql_function_defs: Shared<HashMap<PgProcOid, String>>,
    /// `pg_partitioned_table.partattrs` of each partitioned table: the
    /// partition key's attnums, `0` for an expression.
    pub(crate) partition_keys: Shared<HashMap<PgClassOid, Vec<i16>>>,
    /// `pg_partitioned_table.partexprs`: the key expressions' parse trees,
    /// which `ExecFindPartition` evaluates for every row a write routes.
    pub(crate) partition_key_exprs:
        Shared<HashMap<PgClassOid, Vec<crate::pg_catalog::SerializedAst>>>,
    /// `pg_trigger`: each relation's triggers (name and function).
    pub(crate) triggers: Shared<HashMap<PgClassOid, Vec<crate::ddl::triggers::Trigger>>>,
    /// `pg_policy`: each relation's row-security policy names.
    pub(crate) policies: Shared<HashMap<PgClassOid, Vec<crate::ddl::policies::Policy>>>,
    /// `pg_rewrite` rule names added by CREATE RULE, per relation.
    pub(crate) rules: Shared<HashMap<PgClassOid, Vec<crate::ddl::rules::Rule>>>,
    /// What the rewriter needs to auto-update each view created by DDL
    /// (view_query_is_auto_updatable / view_col_is_auto_updatable over its
    /// stored query).
    pub(crate) view_updatability: Shared<HashMap<PgClassOid, crate::ddl::views::ViewUpdatability>>,
    /// What each view's (and materialized view's) query resolved its names
    /// to when it was defined: PG stores the query bound to OIDs and
    /// attnums, the analyzer its text, which it re-analyzes only while it
    /// still resolves alike (see [`crate::ddl::views::reanalyze_view`]).
    pub(crate) view_references: Shared<HashMap<PgClassOid, Vec<crate::ddl::depend::Reference>>>,
    /// What each view's stored query reads, runs and changes, collected
    /// while the view was defined: the relations and columns whose
    /// privileges a statement reading the view checks as the view's owner
    /// (or the caller, for `security_invoker`), the routines it calls and
    /// the sequences its `nextval` / `currval` / `setval` name.
    pub(crate) view_access: Shared<HashMap<PgClassOid, crate::privileges::ViewAccess>>,
    /// The views with a CHECK OPTION: an INSERT into one evaluates the
    /// view query's WHERE (as the caller) to check the stored rows.
    pub(crate) check_option_views: Shared<std::collections::HashSet<PgClassOid>>,
    /// The views whose CHECK OPTION is `CASCADED`: a write through them
    /// evaluates the WHERE of every view below too (`rewriteTargetView`).
    pub(crate) cascaded_check_option_views: Shared<std::collections::HashSet<PgClassOid>>,
    /// The sequences each column default's (or generation expression's)
    /// `nextval` / `currval` / `setval` calls name, with the privileges
    /// each needs: what filling the column runs. A bare `'s'::regclass`
    /// constant records a `pg_depend` edge but calls no sequence function.
    pub(crate) default_sequence_perms:
        Shared<HashMap<(PgClassOid, i16), Vec<crate::privileges::SequencePrivileges>>>,
    /// `pg_class.reloftype` of typed tables (`CREATE TABLE ... OF type`).
    pub(crate) typed_tables: Shared<HashMap<PgClassOid, PgTypeOid>>,
    /// Tables with row-level security enabled (`relrowsecurity`): their
    /// policies may hide rows, so a foreign key into one doesn't promise
    /// the referenced row is visible.
    pub(crate) row_security: Shared<std::collections::HashSet<PgClassOid>>,
    /// Tables with `FORCE ROW LEVEL SECURITY` (`relforcerowsecurity`): row
    /// security applies to the table's owner too (`check_enable_rls`).
    pub(crate) force_row_security: Shared<std::collections::HashSet<PgClassOid>>,
    /// Tables whose triggers were all disabled (`DISABLE TRIGGER ALL`), the
    /// internal ones enforcing foreign keys included, at some point of the
    /// migrations, even if enabled again since: rows written meanwhile were
    /// never checked against their foreign keys, so a foreign key from or
    /// to one no longer promises anything.
    pub(crate) ri_triggers_ever_disabled: Shared<std::collections::HashSet<PgClassOid>>,
    /// The migrations set `session_replication_role`, which turns off the
    /// triggers enforcing foreign keys (in `replica` mode) for whatever
    /// they wrote meanwhile.
    pub(crate) fk_checks_bypassed: bool,
    /// A migration statement explicitly set `session_replication_role` to
    /// `replica` (or to a value it doesn't state): rows it wrote meanwhile
    /// skipped every foreign key's check (`ddl::fk_bypass`).
    pub(crate) fk_replica_role_set: bool,
    /// The `indisclustered` index of each table (CLUSTER ... USING,
    /// ALTER TABLE ... CLUSTER ON).
    pub(crate) clustered_indexes: Shared<HashMap<PgClassOid, PgClassOid>>,
    /// `pg_statistic_ext`: extended statistics objects.
    pub(crate) statistics: Shared<Vec<crate::ddl::statistics::StatisticsObject>>,
    /// `relam` of indexes created with a non-default access method
    /// (btree when absent).
    pub(crate) index_access_methods: Shared<HashMap<PgClassOid, String>>,
    /// Partition index -> the partitioned index it belongs to (PG keeps
    /// these in `pg_inherits`).
    pub(crate) index_parents: Shared<HashMap<PgClassOid, PgClassOid>>,
    /// Indexes of DEFERRABLE constraints (`pg_index.indimmediate = false`).
    pub(crate) nonimmediate_indexes: Shared<std::collections::HashSet<PgClassOid>>,
    /// Indexes with `pg_index.indisvalid = false`: a partitioned index
    /// created ON ONLY a table with partitions, until every partition has
    /// one attached.
    pub(crate) invalid_indexes: Shared<std::collections::HashSet<PgClassOid>>,
    /// What `pg_index` keeps per key column beyond `indkey` (`indclass`,
    /// `indcollation`, `indoption`, `indnullsnotdistinct`) and an exclusion
    /// constraint's operators, for the indexes DDL creates.
    pub(crate) index_keys: Shared<HashMap<PgClassOid, crate::ddl::indexes::IndexKeys>>,
    /// The `attname`s of the indexes whose columns are no longer named
    /// after their table's columns (ChooseIndexColumnNames): one renamed
    /// with ALTER TABLE index RENAME COLUMN, or the table's column renamed
    /// after the index was built (PG keeps the index's own name). Every
    /// other index's are derived ([`crate::ddl::indexes::index_attnames`]).
    pub(crate) index_attnames: Shared<HashMap<PgClassOid, Vec<String>>>,
    /// The column names the relcache entry of an index keeps for the rest
    /// of the transaction although they were renamed since: an index
    /// created in the transaction, or given a new relfilenode in it
    /// (TRUNCATE, REINDEX, CLUSTER, an ALTER COLUMN TYPE rebuild), keeps
    /// its entry, whose tuple descriptor RelationReloadIndexInfo doesn't
    /// rebuild — and generateClonedIndexStmt copies a clone's column names
    /// from it. See [`crate::ddl::indexes::relcache_index_attnames`].
    pub(crate) relcache_index_attnames: Shared<HashMap<PgClassOid, Vec<String>>>,
    /// The indexes given a new relfilenode in the current transaction.
    pub(crate) indexes_with_new_relfilenode: Shared<std::collections::HashSet<PgClassOid>>,
    /// The tables that may have been given new storage in the current
    /// transaction (`rd_newRelfilelocatorSubid`): truncated, rewritten, or
    /// named by any ALTER TABLE. COPY FREEZE takes them.
    pub(crate) tables_with_new_relfilenode: Shared<std::collections::HashSet<PgClassOid>>,
    /// The OID PG gives an index rebuilt by ALTER COLUMN TYPE (a new
    /// object), where the analyzer keeps the old one: what orders indexes
    /// as PG's OID order does (see `ddl::indexes::index_order`).
    pub(crate) rebuilt_index_oids: Shared<HashMap<PgClassOid, u32>>,
    /// The first OID of the current transaction: what has a larger one was
    /// created in it.
    pub(crate) transaction_oid_floor: u32,
    /// The statement being applied runs inside a transaction block
    /// (explicit or implicit), where PreventInTransactionBlock refuses it.
    pub(crate) in_transaction_block: bool,
    /// `pg_sequence` rows of the sequences migrations create.
    pub(crate) sequence_params: Shared<HashMap<PgClassOid, crate::ddl::seqparams::SeqParams>>,
    /// Foreign-data wrappers, servers, user mappings, foreign tables'
    /// servers.
    pub(crate) foreign_data: crate::ddl::fdw::ForeignData,
    /// The OIDs of the access methods migrations create (`pg_am.oid`), by
    /// name: the identity `pg_depend` rows name. The seeded ones are pinned.
    pub(crate) access_method_oids: HashMap<String, crate::oid::PgGenericOid>,
    /// The members of operator families migrations create, with what
    /// they depend on (see [`crate::ddl::opfamily_members`]).
    pub(crate) family_members: Vec<crate::ddl::opfamily_members::FamilyMember>,
    /// The extension whose scripts are running.
    pub(crate) installing_extension: Option<String>,
    /// The index of each table's `REPLICA IDENTITY USING INDEX`
    /// (`relreplident = 'i'`).
    pub(crate) replica_identity_indexes: Shared<HashMap<PgClassOid, PgClassOid>>,
    /// `relreplident` of the tables set to REPLICA IDENTITY NOTHING (`n`)
    /// or FULL (`f`); absent means DEFAULT, or USING INDEX (above).
    pub(crate) replica_identity_kinds: Shared<HashMap<PgClassOid, char>>,
    /// Tables with the `user_catalog_table` storage parameter on.
    pub(crate) user_catalog_tables: Shared<std::collections::HashSet<PgClassOid>>,
    /// Logical-replication publications.
    pub(crate) publications: Shared<Vec<crate::ddl::publications::Publication>>,
    /// `relpersistence` of unlogged (`u`) and temporary (`t`) relations;
    /// absent means permanent.
    pub(crate) relpersistence: Shared<HashMap<PgClassOid, char>>,
    /// The migration session's temporary schema (`pg_temp`), once a
    /// temporary relation was created.
    pub(crate) temp_namespace: Option<PgNamespaceOid>,
    /// Whether migrations are being applied. Temporary objects belong to
    /// the migration runner's session: queries analyzed afterwards (in an
    /// application session) don't see them.
    /// The source text of the statement being applied (from its RawStmt
    /// location), for the checks that hand a statement back to libpg_query
    /// (PL/pgSQL compilation). `None` outside `apply_sql`.
    pub(crate) statement_sql: Option<String>,
    pub(crate) in_migration: bool,
    /// How migrations are run. `None` (the default): each is sent as one
    /// bare simple query, as `batch_execute` alone does.
    /// `Some(use_transaction)`: as the migration runner runs them — in a
    /// transaction of its own when `use_transaction`, unless the file opts
    /// out with `-- no-transaction`, and otherwise one statement at a time.
    /// The `pg_sanity` mirror sends them the same way.
    pub(crate) migration_runner: Option<bool>,
    /// `ON COMMIT DROP` temporary tables of the current transaction.
    pub(crate) on_commit_drop: Shared<Vec<PgClassOid>>,
    /// Materialized views created or refreshed WITH NO DATA.
    pub(crate) unpopulated_matviews: Shared<std::collections::HashSet<PgClassOid>>,
    /// Encoding conversions (`pg_conversion`): the built-in ones and those
    /// migrations create.
    pub(crate) conversions: Shared<Vec<PgConversion>>,
    /// Event triggers and the function each executes.
    pub(crate) event_triggers: Shared<Vec<(String, crate::oid::PgProcOid)>>,
    /// Enum labels added in the current transaction to a type created
    /// before it: unusable until committed (check_safe_enum_use).
    pub(crate) uncommitted_enum_labels: Shared<std::collections::HashSet<(PgTypeOid, String)>>,
    /// Enum types created in the current transaction (their new labels
    /// are safe).
    pub(crate) enums_created_in_transaction: Shared<std::collections::HashSet<PgTypeOid>>,
    /// `pg_partitioned_table`: strategy and key types.
    pub(crate) partition_specs:
        Shared<HashMap<PgClassOid, crate::ddl::tables::partbound::PartSpec>>,
    /// Every column a partitioned table's key reads — as a key column or
    /// inside a key expression (`has_partition_attrs`).
    pub(crate) partition_key_attrs: Shared<HashMap<PgClassOid, Vec<i16>>>,
    /// Partitioned tables whose key reads the whole row: an expression
    /// over every column, which has_partition_attrs doesn't count as
    /// reading any one of them.
    pub(crate) partition_key_whole_row: Shared<std::collections::HashSet<PgClassOid>>,
    /// Foreign keys' actions, match type, deferrability and parent
    /// (`confupdtype`, ..., `conparentid`).
    pub(crate) fk_details:
        Shared<HashMap<PgConstraintOid, crate::ddl::tables::foreign_keys::FkDetails>>,
    /// `relpartbound` of each partition.
    pub(crate) partition_bounds: Shared<HashMap<PgClassOid, crate::ddl::tables::partbound::Bound>>,
    /// CHECK constraints' expressions and `connoinherit`.
    pub(crate) check_defs:
        Shared<HashMap<PgConstraintOid, crate::ddl::tables::check_inherit::CheckDef>>,
    /// The stored expressions (by a hash of their tree) whose names are
    /// bound to the objects they found (see
    /// [`crate::ddl::stored_exprs::bind_stored_expressions`]): a later
    /// statement's search path doesn't rebind them.
    pub(crate) bound_stored_exprs: Shared<std::collections::HashSet<u64>>,
    /// The stored expressions (by tree hash) whose datetime literals hold
    /// their canonical text ([`crate::ddl::stored_exprs`]).
    pub(crate) settled_stored_exprs: Shared<std::collections::HashSet<u64>>,
    /// For each stored expression (by slot), the tree hash whose
    /// `regrole` / `regdatabase` constants were refused or found harmless
    /// ([`crate::ddl::stored_exprs::bind_stored_expressions`]). Cleared
    /// when a statement changes a column's type, which changes what a
    /// literal coerces to.
    pub(crate) refused_stored_exprs: Shared<HashMap<crate::ddl::stored_exprs::Slot, u64>>,
    /// The write counts of the catalog tables stored expressions live in
    /// ([`Shared::version`]) as of the last pass over them
    /// ([`crate::ddl::stored_exprs::bind_stored_expressions`]): when they
    /// are unchanged, no stored expression was added, changed or removed
    /// since, and there is nothing to do. `None` before the first pass.
    pub(crate) stored_expr_versions: Option<[u64; crate::ddl::stored_exprs::STORED_EXPR_SOURCES]>,
    /// The datetime literals of stored expressions whose value wasn't known
    /// when they were written (a zone-less timestamptz in the server's
    /// unknown zone, `today`): read again later, under other settings, they
    /// would be taken for another value, so they never are.
    pub(crate) unsettled_datetime_literals: Shared<std::collections::HashSet<String>>,
    /// Tables and materialized views with a TOAST table (`reltoastrelid`):
    /// the CREATE or ALTER that first left them with a column needing one
    /// (needs_toast_table) made it, and it stays.
    pub(crate) toast_tables: Shared<std::collections::HashSet<PgClassOid>>,
    /// The tables whose heap was rewritten since [`Self::toast_tables`] was
    /// last brought up to date (see
    /// [`crate::ddl::tables::toast::heap_rewritten`]).
    pub(crate) toast_rewrites: Shared<std::collections::HashSet<PgClassOid>>,
    /// Views with the `security_barrier` option: the planner doesn't pull
    /// them up into the query reading them.
    pub(crate) security_barrier_views: Shared<std::collections::HashSet<PgClassOid>>,
    /// Views with the `security_invoker` option: their query reads its
    /// relations with the privileges of the statement's role, not the
    /// view owner's.
    pub(crate) security_invoker_views: Shared<std::collections::HashSet<PgClassOid>>,
    /// Relations whose definition the migrations replaced or altered
    /// (`CREATE OR REPLACE VIEW`, `ALTER VIEW ... RENAME`). A seeded
    /// `pg_catalog` system view among them no longer carries the guarantees
    /// its seeded definition had (see `simplify::dedup`'s allowlist).
    pub(crate) modified_relations: Shared<std::collections::HashSet<PgClassOid>>,
    /// `attstorage` of the columns whose storage isn't their type's
    /// `typstorage` (a STORAGE clause, ALTER COLUMN SET STORAGE).
    pub(crate) attr_storage: Shared<HashMap<(PgClassOid, i16), TypStorage>>,
    /// Each relation's highest attnum yet (`relnatts`): PG keeps a dropped
    /// column's pg_attribute row, so a column added after it takes the
    /// next attnum, not the one after the last column left.
    pub(crate) attnum_high_water: Shared<HashMap<PgClassOid, i16>>,
    /// `attcompression` of the columns with a compression method set
    /// (`pglz` / `lz4`; a column without one uses the server's default).
    pub(crate) attr_compression: Shared<HashMap<(PgClassOid, i16), &'static str>>,
    /// The columns whose `attcollation` the analyzer can't know: a CREATE
    /// TABLE AS column whose collation the planner may change in ways it
    /// doesn't model (see [`crate::expr::Planned::Unknown`]), and the
    /// columns that copy it (a view or table reading it as is, an
    /// inheritance child, LIKE). Their `attcollation` is the default one,
    /// which conflicts with no other implicit collation, and the checks that
    /// compare it with another column's skip them: whatever PG stored, the
    /// analyzer accepts.
    pub(crate) uncertain_collations: Shared<std::collections::HashSet<(PgClassOid, i16)>>,
    /// The column / relation dependencies of policies, triggers, rules and
    /// SQL-standard function bodies.
    pub(crate) column_deps: Shared<crate::ddl::coldeps::ColumnDeps>,
    /// The migration session's prepared statements (PREPARE), by name.
    pub(crate) prepared_statements:
        Shared<HashMap<String, crate::ddl::prepared::PreparedStatement>>,
    /// The migration session's open cursors (DECLARE).
    pub(crate) cursors: crate::ddl::cursors::Cursors,
    /// The cluster's roles, their memberships and attributes (`pg_authid` /
    /// `pg_auth_members`).
    pub(crate) roles: Shared<crate::ddl::roles::Roles>,
    /// Object owners, ACLs, column ACLs and default privileges.
    pub(crate) acls: Shared<crate::ddl::acl::Acls>,
    /// The seed's `pg_acl` rows, kept verbatim so `to_seed` round-trips the
    /// seed exporter's output (the internal ACL state also holds ACLs
    /// migrations created, which the exporter never writes).
    pub(crate) seed_acls: Shared<Vec<SeedAcl>>,
    /// One past the largest OID the seed holds: anything below it is a
    /// built-in object, owned by the bootstrap superuser.
    pub(crate) seed_oid_end: u32,
    /// `pg_type.typsubscript` of user base types, as the handler function's
    /// name (`hstore_subscript_handler`), set by `CREATE TYPE (SUBSCRIPT =
    /// …)` / `ALTER TYPE … SET (SUBSCRIPT = …)`. Built-in types aren't
    /// listed: theirs follow from `typelem` (the array handlers) and jsonb.
    next_oid: std::num::NonZeroU32,

    /// Lazy-initialized PG sanity mirror used by the `pg_sanity` feature to
    /// cross-check `apply_sql` / `analyze` against a real PG protocol server.
    /// `None` means the catalog was built from a non-default seed (via
    /// [`PgCatalog::from_seed`]) where no synced live server is available.
    /// The outer `Arc` lets `Clone` share one server across catalog clones —
    /// only the macro caches a clone, and it never enables `pg_sanity`.
    #[cfg(feature = "pg_sanity")]
    pg_sanity: Option<
        std::sync::Arc<std::sync::OnceLock<std::sync::Mutex<crate::pg_sanity::PgSanityServer>>>,
    >,

    /// Set once a migration installs an extension the analyzer bundles but
    /// the mirror's server doesn't ship (pgvector, the PL transforms): PG
    /// rejected that migration, so the sanity check skips every later
    /// mirror call, whose schema it no longer has.
    #[cfg(feature = "pg_sanity")]
    pg_sanity_tainted: bool,

    /// Per-catalog opt-out: tests that exercise behavior PG sanity can't
    /// validate (e.g. ON CONFLICT planner-level checks that the wire-level
    /// `prepare` doesn't reach) flip this on via [`PgCatalog::skip_pg_sanity`]
    /// to silence the sanity check without giving up the compile-time
    /// analyzer assertion.
    #[cfg(feature = "pg_sanity")]
    pg_sanity_skip: bool,

    /// Set by [`Self::pg_sanity_database`]: the database the mirror runs
    /// in, instead of a scratch one of its own.
    #[cfg(feature = "pg_sanity")]
    pg_sanity_database: Option<String>,

    /// Every migration applied so far, in order, for the corpus recorder
    /// (see [`crate::corpus`]).
    #[cfg(feature = "record_corpus")]
    corpus_ddl: Vec<std::sync::Arc<str>>,
    /// The migrations applied successfully so far, for the migration
    /// oracle's corpus (see [`crate::corpus::record_migrations`]).
    #[cfg(feature = "record_corpus")]
    corpus_migrations: Vec<std::sync::Arc<str>>,
    /// Set by [`Self::skip_pg_sanity`]: the migrations after it are not
    /// recorded for the migration oracle.
    #[cfg(feature = "record_corpus")]
    corpus_migrations_skip: bool,
}

/// Starting OID for user-defined objects. Well above PG system OIDs (~16384).
const USER_OID_START: u32 = 100_000;

/// How many objects a catalog holds, by kind: the ones its migrations
/// created (OID >= [`USER_OID_START`]), not the seeded system catalog.
/// Objects an extension owns count as the extension only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct UserObjectCounts {
    pub tables: usize,
    pub views: usize,
    pub indexes: usize,
    pub sequences: usize,
    pub types: usize,
    pub functions: usize,
    pub extensions: usize,
}

/// A relation and its columns — `(relname, [(attname, atttypid, attnotnull)])`
/// — as surfaced by [`PgCatalog::iter_relations`] for the differential fuzzer.
#[cfg(any(test, feature = "internal"))]
pub type FuzzRelation = (String, Vec<(String, PgTypeOid, bool)>);

/// `USER_OID_START` as a [`NonZeroU32`]. Validated at compile time so the
/// `next_oid` counter can be a `NonZeroU32` from construction onward without
/// a runtime check at each `alloc_oid` call.
const USER_OID_START_NZ: std::num::NonZeroU32 = match std::num::NonZeroU32::new(USER_OID_START) {
    Some(v) => v,
    None => panic!("USER_OID_START must be non-zero"),
};

// ─── Construction ──────────────────────────────────────────────────────────

impl PgCatalog {
    /// The pseudo-role the migrations run as when no `SET ROLE` / `SET
    /// SESSION AUTHORIZATION` is active: the connecting user, unknown to the
    /// analyzer, taken to be superuser-equivalent and the owner of everything
    /// created without a named role. Its name carries the reserved `pg_`
    /// prefix, so a migration can never create a role that collides with it.
    ///
    /// The migrations' user IS the bootstrap superuser (`Roles::bootstrap`):
    /// the oracle connects as that role, and a deployment's connecting user
    /// is assumed to be it. The model keeps two ids because the connecting
    /// user's name is otherwise unknown, but every recorded grantor, owner,
    /// default-privilege key and identity comparison unifies them
    /// (`Roles::canonical`), and messages print the bootstrap's name, which
    /// is the name PG prints for the same role.
    ///
    /// The `has_*_privilege` queries accept it where they accept a role name.
    pub const MIGRATIONS_USER: &'static str = "pg_typedpg_migrations_user";

    /// Create a catalog seeded with the embedded PG19 snapshot.
    ///
    /// Returns an [`AnalyzeError`] only if the embedded `seed.json` fails to
    /// deserialize — a build-time invariant of the analyzer crate that would
    /// only fire on a corrupted seed regeneration. Surfacing it as an error
    /// (rather than a panic) lets host processes such as the `sql!` macro
    /// report the failure cleanly.
    pub fn new() -> Result<Self, AnalyzeError> {
        #[cfg(not(feature = "pg_sanity"))]
        {
            Ok(Self::from_seed(load_seed()?))
        }
        #[cfg(feature = "pg_sanity")]
        {
            // Only `new()` (default seed) gets a PG sanity mirror — `from_seed`
            // with arbitrary seeds can't be reproduced on a fresh PG sanity
            // instance.
            let mut cat = Self::from_seed(load_seed()?);
            cat.pg_sanity = Some(std::sync::Arc::new(std::sync::OnceLock::new()));
            // The mirror's session: its user and its scratch database,
            // which `CURRENT_USER` and privilege errors name.
            if let Some(user) = crate::pg_sanity::connecting_user() {
                cat.set_connecting_user(&user);
            }
            cat.set_database_name(&crate::pg_sanity::scratch_db_name());
            Ok(cat)
        }
    }

    /// Build a catalog from a serialized seed. `next_oid` is set to one past
    /// the max OID seen in the seed (or [`USER_OID_START`] if higher), so
    /// freshly allocated user objects can never collide with PG19's
    /// information_schema tables (which sit above 100k).
    pub fn from_seed(seed: PgCatalogSeed) -> Self {
        let mut cat = Self::empty();

        let mut max_oid: u32 = USER_OID_START;
        let bump = |oid: u32, m: &mut u32| {
            if oid > *m {
                *m = oid;
            }
        };
        for n in &seed.pg_namespace {
            bump(n.oid.get(), &mut max_oid);
        }
        for t in &seed.pg_type {
            bump(t.oid.get(), &mut max_oid);
        }
        for c in &seed.pg_class {
            bump(c.oid.get(), &mut max_oid);
        }
        for p in &seed.pg_proc {
            bump(p.oid.get(), &mut max_oid);
        }
        for o in &seed.pg_operator {
            bump(o.oid.get(), &mut max_oid);
        }
        for c in &seed.pg_cast {
            bump(c.oid.get(), &mut max_oid);
        }
        for e in &seed.pg_extension {
            bump(e.oid.get(), &mut max_oid);
        }
        for l in &seed.pg_language {
            bump(l.oid.get(), &mut max_oid);
        }
        for e in &seed.pg_enum {
            bump(e.oid.get(), &mut max_oid);
        }
        // `max_oid` always carries a value >= `USER_OID_START` (the seed
        // bumper started there), so the `+1` cannot wrap and the result is
        // always >= `USER_OID_START + 1` — non-zero by construction.
        cat.seed_oid_end = max_oid.saturating_add(1);
        cat.next_oid = std::num::NonZeroU32::new(max_oid.saturating_add(1).max(USER_OID_START))
            .unwrap_or(USER_OID_START_NZ);
        cat.transaction_oid_floor = cat.next_oid.get();

        for ns in seed.pg_namespace {
            cat.namespace_by_name.insert(ns.nspname.clone(), ns.oid);
            cat.pg_namespace.insert(ns.oid, ns);
        }
        for t in seed.pg_type {
            cat.type_by_qname
                .insert((t.typnamespace, t.typname.clone()), t.oid);
            cat.pg_type.insert(t.oid, t);
        }
        for c in seed.pg_class {
            cat.class_by_qname
                .insert((c.relnamespace, c.relname.clone()), c.oid);
            cat.pg_class.insert(c.oid, c);
        }
        for a in seed.pg_attribute {
            cat.pg_attribute.entry(a.attrelid).or_default().push(a);
        }
        for v in cat.pg_attribute.values_mut() {
            v.sort_by_key(|a| a.attnum);
        }
        for e in seed.pg_enum {
            cat.pg_enum.entry(e.enumtypid).or_default().push(e);
        }
        for v in cat.pg_enum.values_mut() {
            v.sort_by(|a, b| {
                a.enumsortorder
                    .partial_cmp(&b.enumsortorder)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        for r in seed.pg_range {
            cat.pg_range.insert(r.rngtypid, r);
        }
        for p in seed.pg_proc {
            cat.proc_by_qname
                .entry((p.pronamespace, p.proname.clone()))
                .or_default()
                .push(p.oid);
            cat.pg_proc.insert(p.oid, p);
        }
        for a in seed.pg_aggregate {
            cat.pg_aggregate.insert(a.aggfnoid, a);
        }
        for o in seed.pg_operator {
            cat.operator_by_qname
                .entry((o.oprnamespace, o.oprname.clone()))
                .or_default()
                .push(o.oid);
            cat.pg_operator.insert(o.oid, o);
        }
        for c in seed.pg_cast {
            cat.cast_by_pair.insert((c.castsource, c.casttarget), c.oid);
            cat.pg_cast.insert(c.oid, c);
        }
        for e in seed.pg_extension {
            cat.extension_by_name.insert(e.extname.clone(), e.oid);
            cat.pg_extension.insert(e.oid, e);
        }
        cat.pg_depend = seed.pg_depend.into();
        cat.pg_inherits = seed.pg_inherits.into();
        for c in seed.pg_constraint {
            cat.pg_constraint.insert(c.oid, c);
        }
        for i in seed.pg_index {
            cat.pg_index.insert(i.indexrelid, i);
        }
        for r in seed.pg_rewrite {
            cat.pg_rewrite.insert(r.oid, r);
        }
        for c in seed.pg_collation {
            cat.collation_by_qname
                .insert((c.collnamespace, c.collname.clone()), c.oid);
            cat.pg_collation.insert(c.oid, c);
        }
        cat.pg_am = seed.pg_am.into();
        cat.pg_opfamily = seed.pg_opfamily.into();
        cat.pg_opclass = seed.pg_opclass.into();
        cat.pg_amop = seed.pg_amop.into();
        cat.pg_settings = seed.pg_settings.into();
        cat.pg_ts_objects = seed.pg_ts_objects.into();
        cat.pg_ts_config_map = seed.pg_ts_config_map.into();
        cat.conversions = seed.pg_conversion.into();
        cat.pg_language = seed
            .pg_language
            .into_iter()
            .map(|l| (l.oid, l))
            .collect::<HashMap<_, _>>()
            .into();
        if cat.pg_language.is_empty() {
            cat.pg_language = default_languages().into();
        }
        for (oid, definition) in seed.sql_function_defs {
            cat.add_sql_function_def(oid, definition);
        }
        for acl in &seed.pg_acl {
            cat.load_seed_acl(acl);
        }
        cat.seed_acls = Shared::new(seed.pg_acl);
        // initdb makes `pg_database_owner` the owner of the `public` schema;
        // every other built-in object belongs to the bootstrap superuser.
        if let (Some(public), Some(database_owner)) = (
            cat.namespace_oid("public"),
            cat.roles.id("pg_database_owner"),
        ) {
            cat.set_object_owner(crate::ddl::acl::AclObject::Schema(public), database_owner);
        }
        cat.search_path_guc = crate::ddl::session::SearchPathGuc::with_default(&seed.search_path);
        cat.refresh_search_path();
        cat
    }

    /// Build an empty catalog (no seed). Reserved for the view-AST rewrite
    /// walker, which needs a placeholder handle when descending into
    /// subselects whose RangeVars are already fully qualified.
    fn empty() -> Self {
        Self {
            pg_namespace: Shared::default(),
            pg_type: Shared::default(),
            pg_class: Shared::default(),
            pg_proc: Shared::default(),
            pg_aggregate: Shared::default(),
            pg_operator: Shared::default(),
            pg_cast: Shared::default(),
            pg_extension: Shared::default(),
            pg_attribute: Shared::default(),
            pg_enum: Shared::default(),
            pg_range: Shared::default(),
            pg_depend: Shared::default(),
            pg_inherits: Shared::default(),
            pg_constraint: Shared::default(),
            pg_index: Shared::default(),
            pg_rewrite: Shared::default(),
            pg_collation: Shared::default(),
            pg_am: Shared::default(),
            pg_opfamily: Shared::default(),
            pg_opclass: Shared::default(),
            pg_amop: Shared::default(),
            pg_settings: Shared::default(),
            pg_ts_objects: Shared::default(),
            pg_ts_config_map: Shared::default(),
            pg_language: Shared::default(),
            ts_definitions: Default::default(),
            cluster_objects: Default::default(),
            transforms: Shared::default(),
            prepared_statements: Shared::default(),
            cursors: Default::default(),
            namespace_by_name: Shared::default(),
            type_by_qname: Shared::default(),
            class_by_qname: Shared::default(),
            proc_by_qname: Shared::default(),
            operator_by_qname: Shared::default(),
            cast_by_pair: Shared::default(),
            extension_by_name: Shared::default(),
            collation_by_qname: Shared::default(),
            search_path: Vec::new(),
            search_path_guc: Default::default(),
            session_identity: Default::default(),
            domain_constraints: Shared::default(),
            domain_defaults: Shared::default(),
            domain_default_exprs: Shared::default(),
            domain_default_sequence_perms: Shared::default(),
            attr_default_types: Shared::default(),
            attr_default_exprs: Shared::default(),
            generated_refs: Shared::default(),
            check_function_bodies: crate::ddl::session::BoolGuc::new(true),
            allow_system_table_mods: crate::ddl::session::BoolGuc::new(false),
            row_security_guc: crate::ddl::session::BoolGuc::new(true),
            database_row_security: None,
            timezone_utc: crate::ddl::session::BoolGuc::new(true),
            timezone: crate::ddl::session::Guc::new(crate::ddl::session::TimeZone::Set(
                "UTC".to_owned(),
            )),
            datestyle: crate::ddl::session::Guc::new(Some(crate::ddl::session::DEFAULT_DATESTYLE)),
            intervalstyle: crate::ddl::session::Guc::new(Some(
                typedpg_pg_query::eval::IntervalStyle::Postgres,
            )),
            float_digits: crate::ddl::session::Guc::new(Some(1)),
            bytea_escape: crate::ddl::session::Guc::new(Some(false)),
            custom_settings: Default::default(),
            planner_settings_changed: false,
            inline_sql_bodies: Shared::default(),
            procs_with_config: Shared::default(),
            routine_bodies: Shared::default(),
            inline_body_trust: Shared::default(),
            relation_checks: Default::default(),
            finite_param_types: Default::default(),
            simplify_options: Default::default(),
            proc_default_procs: Shared::default(),
            routine_defaults: Shared::default(),
            types_with_typmodin: Shared::default(),
            expr_type_uses: Shared::default(),
            sql_function_defs: Shared::default(),
            partition_keys: Shared::default(),
            partition_key_exprs: Shared::default(),
            triggers: Shared::default(),
            view_updatability: Shared::default(),
            view_references: Shared::default(),
            view_access: Shared::default(),
            check_option_views: Shared::default(),
            cascaded_check_option_views: Shared::default(),
            default_sequence_perms: Shared::default(),
            policies: Shared::default(),
            rules: Shared::default(),
            typed_tables: Shared::default(),
            row_security: Shared::default(),
            force_row_security: Shared::default(),
            ri_triggers_ever_disabled: Shared::default(),
            fk_checks_bypassed: false,
            fk_replica_role_set: false,
            clustered_indexes: Shared::default(),
            statistics: Shared::default(),
            index_access_methods: Shared::default(),
            index_parents: Shared::default(),
            nonimmediate_indexes: Shared::default(),
            invalid_indexes: Shared::default(),
            index_keys: Shared::default(),
            index_attnames: Shared::default(),
            relcache_index_attnames: Shared::default(),
            indexes_with_new_relfilenode: Shared::default(),
            tables_with_new_relfilenode: Shared::default(),
            rebuilt_index_oids: Shared::default(),
            transaction_oid_floor: USER_OID_START_NZ.get(),
            in_transaction_block: false,
            sequence_params: Shared::default(),
            foreign_data: Default::default(),
            access_method_oids: HashMap::new(),
            family_members: Vec::new(),
            installing_extension: None,
            replica_identity_indexes: Shared::default(),
            replica_identity_kinds: Shared::default(),
            user_catalog_tables: Shared::default(),
            publications: Shared::default(),
            event_triggers: Shared::default(),
            relpersistence: Shared::default(),
            temp_namespace: None,
            in_migration: false,
            migration_runner: None,
            statement_sql: None,
            on_commit_drop: Shared::default(),
            unpopulated_matviews: Shared::default(),
            conversions: Shared::default(),
            uncommitted_enum_labels: Shared::default(),
            enums_created_in_transaction: Shared::default(),
            partition_specs: Shared::default(),
            partition_key_attrs: Shared::default(),
            partition_key_whole_row: Shared::default(),
            fk_details: Shared::default(),
            partition_bounds: Shared::default(),
            check_defs: Shared::default(),
            bound_stored_exprs: Shared::default(),
            settled_stored_exprs: Shared::default(),
            refused_stored_exprs: Shared::default(),
            stored_expr_versions: None,
            unsettled_datetime_literals: Shared::default(),
            toast_tables: Shared::default(),
            toast_rewrites: Shared::default(),
            security_barrier_views: Shared::default(),
            security_invoker_views: Shared::default(),
            modified_relations: Shared::default(),
            attr_storage: Shared::default(),
            attnum_high_water: Shared::default(),
            attr_compression: Shared::default(),
            uncertain_collations: Shared::default(),
            column_deps: Shared::default(),
            roles: Shared::new(crate::ddl::roles::Roles::new()),
            acls: Shared::default(),
            seed_acls: Shared::default(),
            seed_oid_end: 0,
            next_oid: USER_OID_START_NZ,
            #[cfg(feature = "pg_sanity")]
            pg_sanity: None,
            #[cfg(feature = "pg_sanity")]
            pg_sanity_tainted: false,
            #[cfg(feature = "pg_sanity")]
            pg_sanity_skip: false,
            #[cfg(feature = "pg_sanity")]
            pg_sanity_database: None,
            #[cfg(feature = "record_corpus")]
            corpus_ddl: Vec::new(),
            #[cfg(feature = "record_corpus")]
            corpus_migrations: Vec::new(),
            #[cfg(feature = "record_corpus")]
            corpus_migrations_skip: false,
        }
    }

    /// Snapshot the catalog into a JSON-friendly seed. Round-trips with
    /// [`PgCatalog::from_seed`]. The OID allocator and any non-table state
    /// (namespace_by_name and friends) are not part of the seed.
    pub fn to_seed(&self) -> PgCatalogSeed {
        let mut pg_namespace: Vec<_> = self.pg_namespace.values().cloned().collect();
        pg_namespace.sort_by_key(|n| n.oid);

        let mut pg_type: Vec<_> = self.pg_type.values().cloned().collect();
        pg_type.sort_by_key(|t| t.oid);

        let mut pg_enum: Vec<_> = self
            .pg_enum
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect();
        pg_enum.sort_by(|a, b| {
            a.enumtypid.cmp(&b.enumtypid).then(
                a.enumsortorder
                    .partial_cmp(&b.enumsortorder)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
        });

        let mut pg_range: Vec<_> = self.pg_range.values().cloned().collect();
        pg_range.sort_by_key(|r| r.rngtypid);

        let mut pg_class: Vec<_> = self.pg_class.values().cloned().collect();
        pg_class.sort_by_key(|c| c.oid);

        let mut pg_attribute: Vec<_> = self
            .pg_attribute
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect();
        pg_attribute.sort_by_key(|a| (a.attrelid, a.attnum));

        let mut pg_proc: Vec<_> = self.pg_proc.values().cloned().collect();
        pg_proc.sort_by_key(|p| p.oid);

        let mut pg_aggregate: Vec<_> = self.pg_aggregate.values().cloned().collect();
        pg_aggregate.sort_by_key(|a| a.aggfnoid);

        let mut pg_operator: Vec<_> = self.pg_operator.values().cloned().collect();
        pg_operator.sort_by_key(|o| o.oid);

        let mut pg_cast: Vec<_> = self.pg_cast.values().cloned().collect();
        pg_cast.sort_by_key(|c| c.oid);

        let mut pg_extension: Vec<_> = self.pg_extension.values().cloned().collect();
        pg_extension.sort_by_key(|e| e.oid);

        let mut pg_depend = Vec::clone(&self.pg_depend);
        pg_depend.sort_by_key(|d| (d.classid, d.objid, d.objsubid, d.refclassid, d.refobjid));
        // The seed replays its views, which record rows PG exported already.
        let mut seen = std::collections::HashSet::new();
        pg_depend.retain(|d| {
            seen.insert((
                d.classid,
                d.objid,
                d.objsubid,
                d.refclassid,
                d.refobjid,
                d.refobjsubid,
                d.deptype as u8,
            ))
        });

        let mut pg_inherits = Vec::clone(&self.pg_inherits);
        pg_inherits.sort_by_key(|i| (i.inhrelid, i.inhseqno));

        let mut pg_constraint: Vec<_> = self.pg_constraint.values().cloned().collect();
        pg_constraint.sort_by_key(|c| c.oid);

        let mut pg_index: Vec<_> = self.pg_index.values().cloned().collect();
        pg_index.sort_by_key(|i| i.indexrelid);

        let mut pg_rewrite: Vec<_> = self.pg_rewrite.values().cloned().collect();
        pg_rewrite.sort_by_key(|r| r.oid);

        let mut pg_collation: Vec<_> = self.pg_collation.values().cloned().collect();
        pg_collation.sort_by_key(|c| c.oid);

        PgCatalogSeed {
            pg_namespace,
            pg_type,
            pg_enum,
            pg_range,
            pg_class,
            pg_attribute,
            pg_proc,
            pg_aggregate,
            pg_operator,
            pg_cast,
            pg_extension,
            pg_depend,
            pg_inherits,
            pg_constraint,
            pg_index,
            pg_rewrite,
            pg_collation,
            search_path: self.search_path_guc.new_session_setting(),
            pg_am: Vec::clone(&self.pg_am),
            pg_opfamily: Vec::clone(&self.pg_opfamily),
            pg_opclass: Vec::clone(&self.pg_opclass),
            pg_amop: Vec::clone(&self.pg_amop),
            pg_settings: Vec::clone(&self.pg_settings),
            pg_ts_objects: Vec::clone(&self.pg_ts_objects),
            pg_ts_config_map: Vec::clone(&self.pg_ts_config_map),
            pg_conversion: Vec::clone(&self.conversions),
            pg_acl: self.seed_acls.to_vec(),
            pg_language: {
                let mut rows: Vec<_> = self.pg_language.values().cloned().collect();
                rows.sort_by_key(|l| l.oid);
                rows
            },
            sql_function_defs: {
                let mut defs: Vec<_> = self
                    .sql_function_defs
                    .iter()
                    .map(|(&oid, d)| (oid, d.clone()))
                    .collect();
                defs.sort_by_key(|(oid, _)| *oid);
                defs
            },
        }
    }

    /// Record a seeded SQL function's definition and, when PG would inline
    /// it, the expression it stands for.
    fn add_sql_function_def(&mut self, oid: PgProcOid, definition: String) {
        let stmt = typedpg_pg_query::parse(&definition).ok().and_then(|p| {
            match p.tree.stmts.first()?.stmt.as_ref()? {
                typedpg_pg_query::ast::Node::CreateFunctionStmt(s) => Some(s.clone()),
                _ => None,
            }
        });
        if let (Some(stmt), Some(proc)) = (stmt, self.pg_proc.get(&oid))
            && let Some(body) = crate::ddl::function_body::inlinable_body(&stmt, proc)
        {
            self.inline_sql_bodies.insert(oid, Some(body));
        }
        self.sql_function_defs.insert(oid, definition);
    }

    /// Parse and apply all DDL statements in `sql`, mutating the catalog.
    /// `sql` is one migration: its transactions commit or roll back as the
    /// runner's would, and a migration that fails leaves the catalog as its
    /// last transaction found it.
    pub fn apply_sql(&mut self, sql: &str) -> Result<(), DdlError> {
        self.apply_sql_located(sql).map_err(|failure| failure.error)
    }

    /// [`Self::apply_sql`] for the migration file `filename`: an error comes
    /// back as [`DdlError::Migration`], which renders the statement's
    /// message followed by where in the file it is — `--> file:line:col`
    /// and the offending line with a caret — and any hint.
    pub fn apply_migration(&mut self, filename: &str, sql: &str) -> Result<(), DdlError> {
        struct Noop;
        impl MigrationObserver for Noop {}
        self.apply_migration_observed(filename, sql, &mut Noop)
    }

    /// [`Self::apply_migration`], watching `observer` around every statement:
    /// `before` sees the catalog the statement will run against, `after` the
    /// catalog it left. The observer's spans are byte ranges in `sql`.
    pub fn apply_migration_observed(
        &mut self,
        filename: &str,
        sql: &str,
        observer: &mut dyn MigrationObserver,
    ) -> Result<(), DdlError> {
        crate::ddl::with_migration_name(filename, || {
            self.apply_sql_located_observed(sql, Some(observer))
        })
        .map_err(|failure| {
            let message = failure.error.to_string();
            let location =
                failure
                    .location
                    .map(|l| *l)
                    .unwrap_or_else(|| crate::error::CapturedDiagnostic {
                        pg_message: message.clone(),
                        primary: None,
                        secondaries: Vec::new(),
                        hint: None,
                        notes: Vec::new(),
                    });
            let diagnostic = crate::diagnostic::render_in_file(&message, filename, sql, &location);
            DdlError::Migration {
                filename: filename.to_owned(),
                source: Box::new(failure.error),
                diagnostic,
            }
        })
    }

    fn apply_sql_located(&mut self, sql: &str) -> Result<(), crate::ddl::MigrationFailure> {
        self.apply_sql_located_observed(sql, None)
    }

    fn apply_sql_located_observed(
        &mut self,
        sql: &str,
        observer: Option<&mut dyn MigrationObserver>,
    ) -> Result<(), crate::ddl::MigrationFailure> {
        // A file edited on Windows starts with a byte-order mark, which the
        // parser rejects as a syntax error.
        let stripped = typedpg_core::migration_marker::strip_bom(sql);
        let bom = sql.len() - stripped.len();
        let (result, location) = match observer {
            Some(observer) => {
                match crate::ddl::apply_migration_observed(self, stripped, observer, bom) {
                    Ok(()) => (Ok(()), None),
                    Err(failure) => (Err(failure.error), failure.location),
                }
            }
            None => match crate::ddl::apply_migration(self, stripped) {
                Ok(()) => (Ok(()), None),
                Err(failure) => (Err(failure.error), failure.location),
            },
        };
        #[cfg(feature = "pg_sanity")]
        {
            // Code the analyzer couldn't follow may have changed anything:
            // there is nothing left to compare.
            if self.roles.uncertain.catalog {
                self.pg_sanity_tainted = true;
            }
            // A deliberate exception: code that may change the schema's
            // structure out of the analyzer's sight fails the migration,
            // which PG runs. The two catalogs part there.
            if result
                .as_ref()
                .is_err_and(|e| e.to_string().starts_with(crate::ddl::STRUCTURAL_ERROR))
            {
                self.pg_sanity_tainted = true;
            }
            if !self.pg_sanity_tainted && !self.pg_sanity_skip {
                if sql_touches_extension(stripped) {
                    self.run_pg_sanity_extension_apply_check(stripped, &result);
                } else {
                    self.run_pg_sanity_apply_check(stripped, &result);
                }
            }
        }
        #[cfg(feature = "record_corpus")]
        {
            self.corpus_ddl.push(std::sync::Arc::from(stripped));
            if result.is_ok() && !self.corpus_migrations_skip {
                self.corpus_migrations.push(std::sync::Arc::from(stripped));
                crate::corpus::record_migrations(&self.corpus_migrations);
            }
        }
        result.map_err(|error| crate::ddl::MigrationFailure { error, location })
    }

    /// Parse `expr_sql` as a SELECT-list expression (`SELECT <expr>`),
    /// resolve every name slot to a catalog OID against `self`, and return
    /// the serialized AST + bindings. Used by the seed exporter to capture
    /// `pg_index.indexprs` from `pg_get_indexdef` output without requiring
    /// the seed crate to depend on the binding walker directly.
    #[cfg(any(test, feature = "internal", feature = "catalog_export"))]
    pub fn serialize_expression(&self, expr_sql: &str) -> Result<SerializedAst, DdlError> {
        let select = format!("SELECT {expr_sql}");
        crate::ddl::serialize_subnode(self, &select, crate::ddl::views::extract_first_target)
    }

    /// The `pg_constraint` rows of relation `name` (unqualified names go by
    /// the search path), in OID order. Tests assert constraint flags with it.
    #[cfg(any(test, feature = "internal"))]
    pub fn constraints_of_table(&self, name: &str) -> Vec<PgConstraint> {
        let Some(class) = self.resolve_table(None, name) else {
            return Vec::new();
        };
        let mut rows: Vec<PgConstraint> = self
            .pg_constraint
            .values()
            .filter(|c| c.conrelid == class.oid)
            .cloned()
            .collect();
        rows.sort_by_key(|c| c.oid);
        rows
    }

    // ── Introspection for the differential fuzzer (type-directed generation) ──
    //
    // The fuzzer lives in the integration-test crate and can't see `pub(crate)`
    // catalog fields, so these expose just enough of the live catalog to mine
    // real functions / operators / types and build a "type → producers" index.

    /// Every `pg_proc` row (functions, aggregates, window functions, procedures).
    #[cfg(any(test, feature = "internal"))]
    pub fn iter_procs(&self) -> impl Iterator<Item = &PgProc> {
        self.pg_proc.values()
    }

    /// Every `pg_operator` row.
    #[cfg(any(test, feature = "internal"))]
    pub fn iter_operators(&self) -> impl Iterator<Item = &PgOperator> {
        self.pg_operator.values()
    }

    /// Every `pg_type` row.
    #[cfg(any(test, feature = "internal"))]
    pub fn iter_types(&self) -> impl Iterator<Item = &PgType> {
        self.pg_type.values()
    }

    /// Every `pg_class` row (relations, indexes, sequences, …).
    #[cfg(any(test, feature = "internal"))]
    pub fn iter_classes(&self) -> impl Iterator<Item = &PgClass> {
        self.pg_class.values()
    }

    /// How many objects the migrations created, by kind: the catalog's user
    /// objects (OID >= [`USER_OID_START`]), excluding everything the seed
    /// holds. Objects belonging to an extension are counted as the
    /// extension only, not in their own bucket.
    #[cfg(any(test, feature = "internal"))]
    pub fn user_object_counts(&self) -> UserObjectCounts {
        let extension_owned: std::collections::HashSet<(PgClassOid, u32)> = self
            .pg_depend
            .iter()
            .filter(|d| d.deptype == DepType::Extension && d.refclassid == PG_EXTENSION_RELID)
            .map(|d| (d.classid, d.objid.get()))
            .collect();
        let owned = |classid: PgClassOid, oid: u32| extension_owned.contains(&(classid, oid));

        let mut counts = UserObjectCounts::default();
        for class in self.pg_class.values() {
            if class.oid.get() < USER_OID_START || owned(PG_CLASS_RELID, class.oid.get()) {
                continue;
            }
            match class.relkind {
                RelKind::Table | RelKind::Partitioned => counts.tables += 1,
                RelKind::View | RelKind::MaterializedView => counts.views += 1,
                RelKind::Index | RelKind::PartitionedIndex => {
                    // A relation's index is its own, not an extension member:
                    // skip the ones of a relation the extension owns.
                    let table_owned = self
                        .pg_index
                        .get(&class.oid)
                        .and_then(|index| self.pg_class.get(&index.indrelid))
                        .is_some_and(|table| {
                            owned(PG_CLASS_RELID, table.oid.get())
                                || table.relkind == RelKind::ToastTable
                        });
                    if !table_owned {
                        counts.indexes += 1;
                    }
                }
                RelKind::Sequence => counts.sequences += 1,
                _ => {}
            }
        }
        for ty in self.pg_type.values() {
            if ty.oid.get() < USER_OID_START || owned(PG_TYPE_RELID, ty.oid.get()) {
                continue;
            }
            // Arrays are not separately created types, and a table's or
            // view's row type comes with the relation: only an explicitly
            // created composite (`relkind` composite) counts.
            if ty.typelem.is_some() {
                continue;
            }
            let explicit = match ty.typtype {
                TypType::Enum | TypType::Domain | TypType::Range | TypType::Multirange => true,
                TypType::Composite => ty.typrelid.is_some_and(|relid| {
                    self.pg_class
                        .get(&relid)
                        .is_some_and(|class| class.relkind == RelKind::CompositeType)
                }),
                _ => false,
            };
            if explicit {
                counts.types += 1;
            }
        }
        for proc in self.pg_proc.values() {
            if proc.oid.get() >= USER_OID_START && !owned(PG_PROC_RELID, proc.oid.get()) {
                counts.functions += 1;
            }
        }
        counts.extensions = self
            .pg_extension
            .keys()
            .filter(|oid| oid.get() >= USER_OID_START)
            .count();
        counts
    }

    /// The `pg_class` row for an OID, if present.
    #[cfg(any(test, feature = "internal"))]
    pub fn class_row(&self, oid: PgClassOid) -> Option<&PgClass> {
        self.pg_class.get(&oid)
    }

    /// Every `pg_index` row.
    #[cfg(any(test, feature = "internal"))]
    pub fn iter_indexes(&self) -> impl Iterator<Item = &PgIndex> {
        self.pg_index.values()
    }

    /// Every `pg_constraint` row.
    #[cfg(any(test, feature = "internal"))]
    pub fn iter_constraints(&self) -> impl Iterator<Item = &PgConstraint> {
        self.pg_constraint.values()
    }

    /// Every `pg_cast` row.
    #[cfg(any(test, feature = "internal"))]
    pub fn iter_casts(&self) -> impl Iterator<Item = &PgCast> {
        self.pg_cast.values()
    }

    /// The access method an index uses (`btree` when it names none).
    #[cfg(any(test, feature = "internal"))]
    pub fn index_access_method(&self, index: PgClassOid) -> &str {
        self.index_access_methods
            .get(&index)
            .map_or("btree", String::as_str)
    }

    /// Whether the operator family of operator class `opclass` holds an
    /// operator of its access method whose left operand is of type `ty`
    /// (`pg_amop.amoplefttype`). `None` when `opclass` is unknown.
    #[cfg(any(test, feature = "internal"))]
    pub fn opclass_family_has_left_type(
        &self,
        opclass: crate::oid::PgOpclassOid,
        ty: PgTypeOid,
    ) -> Option<bool> {
        let class = self.pg_opclass.iter().find(|c| c.oid == opclass)?;
        Some(self.pg_amop.iter().any(|amop| {
            amop.amopmethod == class.opcmethod
                && amop.amopfamily == class.opcfamily
                && amop.amopfamilynamespace == class.opcfamilynamespace
                && amop.amoplefttype == ty
        }))
    }

    /// Whether `index` backs a PRIMARY KEY / UNIQUE / EXCLUDE constraint.
    #[cfg(any(test, feature = "internal"))]
    pub fn index_backs_constraint(&self, index: PgClassOid) -> bool {
        crate::ddl::tables::partidx::backing_constraint(self, index).is_some()
    }

    /// The CHECK constraint's expression, or `None` for a constraint the
    /// analyzer keeps no expression for.
    #[cfg(any(test, feature = "internal"))]
    pub fn check_expression(
        &self,
        constraint: PgConstraintOid,
    ) -> Option<&typedpg_pg_query::ast::Node> {
        match &self.check_defs.get(&constraint)?.expr {
            crate::ddl::tables::check_inherit::StoredExpr::Written(expr) => (**expr).as_ref(),
            crate::ddl::tables::check_inherit::StoredExpr::Serial(..) => None,
        }
    }

    /// The predicate of a partial index, or `None` for an index without one.
    #[cfg(any(test, feature = "internal"))]
    pub fn index_predicate(&self, index: PgClassOid) -> Option<typedpg_pg_query::ast::Node> {
        let predicate = self.pg_index.get(&index)?.indpred.as_ref()?;
        predicate.ast.clone()
    }

    /// Whether the function call is surely VOLATILE (every overload that can
    /// take its arguments is).
    #[cfg(any(test, feature = "internal"))]
    pub fn call_is_volatile(&self, call: &typedpg_pg_query::ast::FuncCall) -> bool {
        crate::ddl::volatile::surely_volatile(call, self)
    }

    /// Whether `expr` calls a surely VOLATILE function once
    /// expression_planner has inlined the simple SQL functions it calls
    /// (`inline_function`): a VOLATILE SQL function whose body is `SELECT
    /// 1` is no longer volatile. What `contain_volatile_functions` sees of
    /// a column DEFAULT in ATExecAddColumn.
    #[cfg(any(test, feature = "internal"))]
    pub fn expression_is_volatile(&self, expr: &typedpg_pg_query::ast::Node) -> bool {
        crate::ddl::volatile::volatile_after_inlining(expr, self, 0)
    }

    /// Whether altering `column` of `relid` to `type_name` rewrites the
    /// table's rows. `None` when the column or the type can't be resolved.
    #[cfg(any(test, feature = "internal"))]
    pub fn column_type_rewrites(
        &self,
        relid: PgClassOid,
        column: &str,
        type_name: &typedpg_pg_query::ast::TypeName,
        using: Option<&typedpg_pg_query::ast::Node>,
    ) -> Option<bool> {
        let attr = self.attribute_by_name(relid, column)?;
        let new_type = crate::ddl::functions::typename_type_id(self, type_name).ok()?;
        let new_typmod = crate::typmod::encode(self, new_type, type_name).ok()?;
        Some(crate::ddl::tables::alter_type_rewrites_for_lint(
            self, attr, new_type, new_typmod, using,
        ))
    }

    /// The `pg_type` row for an OID, if present.
    #[cfg(any(test, feature = "internal"))]
    pub fn type_row(&self, oid: PgTypeOid) -> Option<&PgType> {
        self.pg_type.get(&oid)
    }

    /// User-visible relations (tables/views) with their columns, as
    /// `(relname, [(attname, atttypid, attnotnull)])`. Skips system catalogs
    /// (anything in `pg_catalog` / `information_schema`). Reuses the existing
    /// [`Self::namespace_name`] for the schema filter.
    #[cfg(any(test, feature = "internal"))]
    pub fn iter_relations(&self) -> Vec<FuzzRelation> {
        let mut out = Vec::new();
        for class in self.pg_class.values() {
            if !matches!(class.relkind, RelKind::Table | RelKind::View) {
                continue;
            }
            match self.namespace_name(class.relnamespace) {
                Some("pg_catalog") | Some("information_schema") | None => continue,
                _ => {}
            }
            let cols = self
                .pg_attribute
                .get(&class.oid)
                .map(|atts| {
                    atts.iter()
                        .filter(|a| a.attnum > 0)
                        .map(|a| (a.attname.clone(), a.atttypid, a.attnotnull))
                        .collect()
                })
                .unwrap_or_default();
            out.push((class.relname.clone(), cols));
        }
        out
    }

    /// Like [`Self::serialize_expression`] but for partial-index predicates
    /// — parses `SELECT 1 WHERE <pred>` and serializes the WHERE node.
    #[cfg(any(test, feature = "internal", feature = "catalog_export"))]
    pub fn serialize_predicate(&self, pred_sql: &str) -> Result<SerializedAst, DdlError> {
        let select = format!("SELECT 1 WHERE {pred_sql}");
        crate::ddl::serialize_subnode(self, &select, crate::ddl::views::extract_where)
    }

    /// Which simplifications [`Self::analyze`] applies to the queries it
    /// analyzes: all of them unless turned off here.
    pub fn set_simplify_options(&mut self, options: crate::simplify::SimplifyOptions) {
        self.simplify_options = options;
    }

    /// Take a parameter of each of `types` (or of a domain over one) to be
    /// finite — never `infinity` / `-infinity` — as when the code generator
    /// binds it from a value that can't be one (a JS `Date`): `to_char`,
    /// `extract` and the like of it are then non-NULL. A name that isn't a
    /// type is an error.
    pub fn assume_finite_parameters(
        &mut self,
        types: &[crate::QualifiedName],
    ) -> Result<(), String> {
        for name in types {
            let t = self
                .resolve_type_by_name(Some(&name.schema), &name.name)
                .ok_or_else(|| format!("type {name} does not exist"))?;
            self.finite_param_types.insert(t.oid);
        }
        Ok(())
    }

    /// The types parameters of are taken to be finite, as the soundness
    /// oracle samples them: built-in ones, whose OIDs the mirror shares (it
    /// resolves a domain over one itself).
    #[cfg(feature = "pg_sanity")]
    fn finite_param_oids(&self) -> std::collections::HashSet<u32> {
        self.finite_param_types.iter().map(|t| t.get()).collect()
    }

    /// Whether a parameter of type `t` is taken to be finite (see
    /// [`PgCatalog::assume_finite_parameters`]).
    pub(crate) fn finite_param(&self, t: PgTypeOid) -> bool {
        !self.finite_param_types.is_empty()
            && self.finite_param_types.contains(&self.unwrap_domain(t))
    }

    /// The [`Type`] a value of the type `name` is described as, or `None`
    /// when there is no such type.
    pub fn type_named(&self, name: &crate::QualifiedName) -> Option<crate::Type> {
        let t = self.resolve_type_by_name(Some(&name.schema), &name.name)?;
        crate::resolve::column_type(t.oid, None, None, self).ok()
    }

    /// Every enum type, each a [`crate::Type::Enum`] as
    /// [`Self::type_named`] describes it, sorted by schema and name.
    pub fn enum_types(&self) -> Vec<crate::Type> {
        let mut enums: Vec<(&str, &str, crate::Type)> = self
            .pg_type
            .values()
            .filter(|t| t.typtype == TypType::Enum)
            .filter_map(|t| {
                let schema = self.namespace_name(t.typnamespace)?;
                let ty = crate::resolve::column_type(t.oid, None, None, self).ok()?;
                Some((schema, t.typname.as_str(), ty))
            })
            .collect();
        enums.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        enums.into_iter().map(|(_, _, ty)| ty).collect()
    }

    /// Analyze a SQL query template against this catalog.
    ///
    /// Lexes `sql` to extract named parameters (`$name`), spreads (`$..name`),
    /// and nullability annotations (`$foo?`, `$foo!`); rewrites the SQL with
    /// positional placeholders; infers parameter and output column types; and
    /// returns everything combined in an [`AnalyzedQuery`].
    pub fn analyze(&self, sql: &str) -> Result<AnalyzedQuery, AnalyzeError> {
        let (_analysis_sql, result) = self.analyze_with_sql(sql);

        #[cfg(feature = "pg_sanity")]
        if !self.pg_sanity_tainted && !self.pg_sanity_skip {
            self.run_pg_sanity_analyze_check(&_analysis_sql, &result);
        }

        #[cfg(feature = "record_corpus")]
        if result.is_ok() {
            crate::corpus::record(&self.corpus_ddl, sql);
        }

        result
    }

    /// [`Self::analyze`] for a statement run by `role`: also fails when the
    /// role may not run it, with PostgreSQL's `permission denied` error —
    /// what preparing and executing it as that role (`SET ROLE`) raises.
    ///
    /// Only roles the migrations create (and PostgreSQL's predefined roles)
    /// can be checked: the catalog knows nothing else of a role. The
    /// statement resolves its unqualified names along the search path the
    /// role's sessions have.
    pub fn analyze_as(&self, sql: &str, role: &str) -> Result<AnalyzedQuery, AnalyzeError> {
        let (_analysis_sql, result) = self.analyze_as_with_sql(sql, role);

        #[cfg(feature = "pg_sanity")]
        if !self.pg_sanity_tainted && !self.pg_sanity_skip {
            self.run_pg_sanity_role_check(&_analysis_sql, role, &result);
        }

        result
    }

    /// [`Self::analyze_as`], with an error's location (see
    /// [`Self::analyze_located`]).
    pub fn analyze_as_located(&self, sql: &str, role: &str) -> Result<AnalyzedQuery, LocatedError> {
        crate::diagnostic::clear_last_primary();
        self.analyze_as(sql, role).map_err(LocatedError::new)
    }

    /// A role the migrations don't create: check_role's wording for SET
    /// ROLE.
    pub(crate) fn unknown_role(role: &str) -> AnalyzeError {
        AnalyzeError::UndefinedObject(crate::ddl::role_not_exist_message(role))
    }

    fn analyze_as_with_sql(
        &self,
        sql: &str,
        role: &str,
    ) -> (String, Result<AnalyzedQuery, AnalyzeError>) {
        if !self.role_exists(role) {
            return (sql.to_owned(), Err(Self::unknown_role(role)));
        }
        let path = self.role_search_path(role);
        crate::privileges::as_role(role, || {
            if path == self.search_path {
                self.analyze_with_sql(sql)
            } else {
                let mut catalog = self.clone();
                catalog.search_path = path;
                catalog.analyze_with_sql(sql)
            }
        })
    }

    /// [`Self::analyze`], with an error's location: the byte offset in `sql`
    /// its diagnostic points at, when it has one. For tools that report the
    /// error in the file the query is written in.
    pub fn analyze_located(&self, sql: &str) -> Result<AnalyzedQuery, LocatedError> {
        crate::diagnostic::clear_last_primary();
        self.analyze(sql).map_err(LocatedError::new)
    }

    /// [`Self::analyze_copy_in`], with an error's location in `target`, as
    /// [`Self::analyze_located`].
    pub fn analyze_copy_in_located(
        &self,
        target: &str,
    ) -> Result<crate::AnalyzedCopyIn, LocatedError> {
        crate::diagnostic::clear_last_primary();
        self.analyze_copy_in(target).map_err(LocatedError::new)
    }

    /// [`Self::query_view`] as role `role`, as [`Self::analyze_as`]
    /// analyzes a statement: the role must be allowed to run it, and its
    /// search path resolves the query's names.
    pub fn query_view_as(&self, sql: &str, role: &str) -> Result<QueryView, LocatedError> {
        self.analyze_as_located(sql, role)?;
        let path = self.role_search_path(role);
        if path == self.search_path {
            self.query_view(sql)
        } else {
            let mut catalog = self.clone();
            catalog.search_path = path;
            catalog.query_view(sql)
        }
    }

    /// This catalog as a session of `role` sees it: unqualified names
    /// resolve along the search path the role's sessions start with (see
    /// [`Self::analyze_as`]). Borrowed when that path is this catalog's own.
    /// Privileges are not checked; for a tool that reads the catalog the
    /// way [`Self::query_view_as`] resolved a query, after that succeeded.
    pub fn with_role_search_path(&self, role: &str) -> std::borrow::Cow<'_, PgCatalog> {
        let path = self.role_search_path(role);
        if path == self.search_path {
            std::borrow::Cow::Borrowed(self)
        } else {
            let mut catalog = self.clone();
            catalog.search_path = path;
            std::borrow::Cow::Owned(catalog)
        }
    }

    /// Analyze `sql` for a tool that reads its parse tree, without applying
    /// the query simplifications.
    ///
    /// The returned [`QueryView::sql`] is the text the analyzer worked on:
    /// named parameters rewritten to `$n`, and spreads materialized as the
    /// sample row analysis uses. Its parse tree is [`QueryView::tree`], and
    /// [`QueryView::original_offset`] maps an offset in that text back to
    /// `sql` as written. [`Self::analyze`] still simplifies as before; this
    /// is the view lint rules run over, so a rule sees the query the user
    /// wrote rather than one a simplification rewrote.
    pub fn query_view(&self, sql: &str) -> Result<QueryView, LocatedError> {
        crate::diagnostic::clear_last_primary();
        let (
            (
                ((analysis, sublink_nullability), null_test_arg_nullable, coalesce_facts),
                redundant_casts,
            ),
            case_else_reachable,
        ) = collecting_redundant_casts(|| {
            collecting_null_check_facts(|| {
                collecting_sublink_nullability(|| {
                    collecting_lint_facts(|| {
                        crate::type_facts::collecting(|| {
                            crate::stack::with_stack(|| self.analyze_parts_here(sql, false))
                        })
                    })
                })
            })
        });
        let (((analysis, result), type_facts), lint_facts) = analysis;
        let analyzed = result.map_err(LocatedError::new)?;
        let tree = analysis.tree.map(|tree| tree.tree).ok_or_else(|| {
            LocatedError::new(AnalyzeError::Internal(format!(
                "the analyzed query has no parse tree: {}",
                analysis.sql
            )))
        })?;
        Ok(QueryView {
            sql: analysis.sql,
            tree,
            analyzed,
            lex: analysis.lex,
            sublink_nullability,
            null_test_arg_nullable,
            coalesce_facts,
            redundant_casts,
            case_else_reachable,
            column_ref_bindings: lint_facts.column_ref_bindings,
            case_condition_not_null: lint_facts.case_condition_not_null,
            type_facts,
            condition_facts: lint_facts
                .condition_facts
                .into_iter()
                .filter_map(|(k, v)| Some((k, v?)))
                .collect(),
            nullified_joins: lint_facts
                .nullified_joins
                .into_iter()
                .filter_map(|(k, v)| Some((k, v?)))
                .collect(),
            case_when_reached: lint_facts.case_when_reached,
            case_when_passed: lint_facts.case_when_passed,
            count_arg_nullable: lint_facts.count_arg_nullable,
            null_test_settled: lint_facts.null_test_settled,
            column_ref_single_value: lint_facts.column_ref_single_value,
            writes: lint_facts.writes,
            relation_uses: lint_facts.relation_uses,
            delete_bases: lint_facts.delete_bases,
            relations_at: lint_facts.relations_at,
        })
    }

    /// Whether the planner certainly folds condition `node` — a WHERE, JOIN
    /// ON or HAVING qual, an AND argument of one, a CASE WHEN — to a
    /// constant (`eval_const_expressions` over immutable operators and
    /// functions of constants): `Some(true)`, or `Some(false)` for FALSE or
    /// NULL (neither is true). `None` when it may depend on the row, a
    /// parameter or the session. Names resolve along this catalog's search
    /// path.
    pub fn condition_constant(&self, node: &typedpg_pg_query::ast::Node) -> Option<bool> {
        crate::expr::plan_fold::certainly_true(Some(node), self)
    }

    /// Inner analyze that also returns the rewritten SQL handed to the
    /// static pass — used by [`Self::analyze`] to mirror the same string on
    /// PG sanity under `pg_sanity`.
    fn analyze_with_sql(&self, sql: &str) -> (String, Result<AnalyzedQuery, AnalyzeError>) {
        crate::stack::with_stack(|| self.analyze_with_sql_here(sql))
    }

    fn analyze_with_sql_here(&self, sql: &str) -> (String, Result<AnalyzedQuery, AnalyzeError>) {
        let (analysis, result) = self.analyze_parts_here(sql, true);
        (analysis.sql, result)
    }

    /// The lexing/analysis pipeline behind [`Self::analyze_with_sql_here`],
    /// with `simplify` deciding whether the query simplifications run.
    ///
    /// The text, parse tree and offset map come back even when the analysis
    /// fails, so callers can point at the same positions the error does.
    fn analyze_parts_here(
        &self,
        sql: &str,
        simplify: bool,
    ) -> (QueryAnalysis, Result<AnalyzedQuery, AnalyzeError>) {
        // PG's wording for each lex-level failure — kept verbatim so the
        // `pg_sanity` prefix check matches. `at or near "..."` echoes a
        // snippet of the offending token; we approximate that by taking
        // ~24 bytes starting at the LexError's reported position.
        fn format_lex_error_pg(e: &crate::lexer::LexError, sql: &str) -> String {
            use crate::lexer::LexError as L;
            let near = |pos: usize| -> String {
                let bytes = sql.as_bytes();
                let mut end = (pos + 24).min(bytes.len());
                // Don't slice mid-char.
                while end < bytes.len() && (bytes[end] & 0xC0) == 0x80 {
                    end += 1;
                }
                let slice = &sql[pos..end];
                // Stop at the first newline if any — PG's `at or near`
                // typically shows a short, single-line snippet.
                let slice = slice.split('\n').next().unwrap_or(slice);
                slice.to_string()
            };
            match e {
                L::UnclosedString { position } => format!(
                    "unterminated quoted string at or near \"{}\"",
                    near(*position)
                ),
                L::UnclosedBlockComment { position } => {
                    format!("unterminated /* comment at or near \"{}\"", near(*position))
                }
                L::UnclosedDollarQuote { tag: _, position } => format!(
                    "unterminated dollar-quoted string at or near \"{}\"",
                    near(*position)
                ),
                L::UnclosedQuotedIdentifier { position } => format!(
                    "unterminated quoted identifier at or near \"{}\"",
                    near(*position)
                ),
                L::ConflictingAnnotations { name, .. } => {
                    crate::lexer::conflicting_annotations_message(name)
                }
            }
        }
        let lex_output = match lex(sql) {
            Ok(l) => l,
            Err(e) => {
                // The lexer's own errors carry a `position` in the original
                // SQL — render them with a snippet so the user sees the
                // offending location. Install a guard with an empty
                // `LexOutput` so offset translation is the identity.
                let empty_lex = crate::param::LexOutput {
                    sql: sql.to_string(),
                    params: Vec::new(),
                    spreads: Vec::new(),
                    rewrites: Vec::new(),
                };
                let error = {
                    let _guard = crate::error::DiagContextGuard::install(sql, &empty_lex);
                    let position = e.position();
                    let span = crate::error::SourceSpan::one_char_at(position);
                    let message = format_lex_error_pg(&e, sql);
                    let raw = crate::error::RawError::lex(message, Some(span));
                    raw.finalize_implicit()
                };
                return (
                    QueryAnalysis {
                        sql: sql.to_string(),
                        lex: empty_lex,
                        tree: None,
                    },
                    Err(error),
                );
            }
        };

        // Collect explicit nullability annotations from the lexer, ordered by
        // positional parameter index (regular params first, then spread fields).
        let mut param_nullability: Vec<Option<bool>> =
            lex_output.params.iter().map(|p| p.nullable).collect();
        for spread in &lex_output.spreads {
            match &spread.fields {
                Some(fields) => param_nullability.extend(
                    fields
                        .iter()
                        .map(|f| if f.nullable { Some(true) } else { None }),
                ),
                // A list spread's one placeholder: its element.
                None => param_nullability.push(None),
            }
        }

        // When the query has spreads, run analysis on a sample SQL where each
        // spread is materialized as a single row of placeholders, so the
        // analyzer can infer the field types from surrounding context. Its
        // offset map leads back to the original SQL like the lexer's does.
        let (analysis_lex, tree) = if lex_output.spreads.is_empty() {
            (lex_output.clone(), None)
        } else {
            let sample_lex = build_spread_sample_sql(&lex_output);
            let (tree, error) = {
                let _guard = crate::error::DiagContextGuard::install(sql, &sample_lex);
                let tree = typedpg_pg_query::parse(&sample_lex.sql).ok();
                let error = check_spread_positions(
                    tree.as_ref().map(|t| &t.tree),
                    &lex_output,
                    &sample_lex,
                )
                .err();
                (tree, error)
            };
            if let Some(error) = error {
                return (
                    QueryAnalysis {
                        sql: sample_lex.sql.clone(),
                        lex: sample_lex,
                        tree,
                    },
                    Err(error),
                );
            }
            (sample_lex, tree)
        };
        let analysis_sql = analysis_lex.sql.clone();
        // `analyze_static` parses the same text; this copy is what lint and
        // other tree consumers read, and a failure here is the same parse
        // failure that analysis reports below.
        let tree = match tree {
            Some(tree) => Some(tree),
            None if !simplify => typedpg_pg_query::parse(&analysis_sql).ok(),
            None => None,
        };

        // Install the diagnostic context so that error sites deep in the
        // analyzer can render snippet + caret + hint against the original
        // SQL.
        let result = {
            let _guard = crate::error::DiagContextGuard::install(sql, &analysis_lex);
            match crate::privileges::checking_role() {
                None => analyze_static(self, &analysis_sql, &param_nullability),
                // `analyze_as`: what the statement requires, checked
                // against the role once it analyzes.
                Some(role) => {
                    let (result, required) = crate::privileges::collect(|| {
                        analyze_static(self, &analysis_sql, &param_nullability)
                    });
                    result.and_then(|ok| self.check_requirements(&role, &required).map(|()| ok))
                }
            }
        };
        let (columns, mut info_params, can_run_as_subquery) = match result {
            Ok(p) => p,
            Err(e) => {
                return (
                    QueryAnalysis {
                        sql: analysis_sql,
                        lex: analysis_lex,
                        tree,
                    },
                    Err(e),
                );
            }
        };

        // Invariant: the analyzer must produce exactly one param entry per
        // positional placeholder the lexer extracted. Surface a mismatch as
        // an Internal error so the macro host process can report it cleanly.
        let expected_param_count = lex_output.params.len()
            + lex_output
                .spreads
                .iter()
                .map(|s| s.fields.as_ref().map_or(1, Vec::len))
                .sum::<usize>();
        if info_params.len() != expected_param_count {
            return (
                QueryAnalysis {
                    sql: analysis_sql.clone(),
                    lex: analysis_lex,
                    tree,
                },
                Err(AnalyzeError::Internal(format!(
                    "analyzer param count ({}) does not match lexer placeholder count ({}) \
                     for SQL: {analysis_sql}",
                    info_params.len(),
                    expected_param_count,
                ))),
            );
        }

        // Merge explicit $foo? / $foo! annotations from the lexer on top of
        // the analyzer's inferred nullability (explicit always wins).
        for (pi, &lexer_nullable) in info_params.iter_mut().zip(param_nullability.iter()) {
            if let Some(explicit) = lexer_nullable {
                pi.nullable = explicit;
            }
        }

        if lex_output.spreads.is_empty() {
            // Simplification runs only without spreads: the rewrite would
            // move their offsets.
            let fused = fuse(
                lex_output.clone(),
                columns,
                info_params,
                can_run_as_subquery,
            )
            .map(|mut analyzed| {
                if simplify {
                    // (Its rewrites aren't the statement as written.)
                    crate::privileges::suspended(|| {
                        crate::simplify::simplify(self, &mut analyzed, &param_nullability)
                    });
                }
                analyzed
            });
            return (
                QueryAnalysis {
                    sql: analysis_sql,
                    lex: analysis_lex,
                    tree,
                },
                fused,
            );
        }
        let fused = fuse(
            lex_output.clone(),
            columns.clone(),
            info_params.clone(),
            can_run_as_subquery,
        )
        .map(|mut analyzed| {
            if let Some(tree) = &tree {
                crate::resolve::prove_array_forms(
                    self,
                    &crate::resolve::Sample {
                        lex_output: &lex_output,
                        sample_lex: &analysis_lex,
                        tree: &tree.tree,
                        nullability: &param_nullability,
                    },
                    &columns,
                    &info_params,
                    &mut analyzed,
                );
            }
            analyzed
        });
        (
            QueryAnalysis {
                sql: analysis_sql,
                lex: analysis_lex,
                tree,
            },
            fused,
        )
    }

    /// Allocate a fresh user-space OID. Returns the [`NonZeroU32`] directly so
    /// callers can re-tag it as the appropriate typed OID kind via
    /// `XxxOid::from_nonzero(...)` (or the equivalent `From<NonZeroU32>`
    /// impl) without the fallible `XxxOid::new(...).expect(...)` round-trip.
    ///
    /// Errors with [`DdlError::Internal`] only when the OID space (`u32`) is
    /// exhausted — practically unreachable in a single analyzer run since
    /// allocation starts at [`USER_OID_START`] (100_000) and steps by one.
    /// The OID the next object will get. Every object a statement creates
    /// gets one at or above the value before it ran, and OIDs are never
    /// reused: comparing an object's OID with that value tells whether the
    /// statement created it.
    #[cfg(any(test, feature = "internal"))]
    pub fn next_oid_value(&self) -> u32 {
        self.next_oid.get()
    }

    /// [`Self::next_oid_value`], for the crate itself.
    #[cfg(not(any(test, feature = "internal")))]
    pub(crate) fn next_oid_value(&self) -> u32 {
        self.next_oid.get()
    }

    pub(crate) fn alloc_oid(&mut self) -> Result<std::num::NonZeroU32, DdlError> {
        let oid = self.next_oid;
        self.next_oid = self
            .next_oid
            .checked_add(1)
            .ok_or_else(|| DdlError::Internal("OID space exhausted".into()))?;
        Ok(oid)
    }

    /// Disable the `pg_sanity` cross-check on this catalog instance for
    /// the rest of its lifetime. Useful when the analyzer enforces a stricter
    /// rule than what PG sanity's wire-level `prepare` validates — e.g. ON
    /// CONFLICT target matching, which real PG rejects at planning time but
    /// PG sanity's `prepare` skips. Without the feature this is a no-op so
    /// callers can always invoke it without `#[cfg]`.
    /// Whether a query can rely on column `attr` never being NULL. PG 18
    /// sets `attnotnull` for a NOT VALID not-null constraint too, but rows
    /// that predate it may still be NULL, so only a validated constraint
    /// counts (the planner's `attnullability == ATTNULLABLE_VALID`). A
    /// column without a constraint row (a seed relation) goes by
    /// `attnotnull`.
    pub(crate) fn attr_proven_not_null(&self, attr: &PgAttribute) -> bool {
        if !attr.attnotnull {
            return false;
        }
        // No constraint row (a seed relation), or any validated one for
        // this column (a parent's beside a child's `NOT VALID` one):
        // proven. Only `NOT VALID` ones: not proven.
        let mut constraints = self.pg_constraint.values().filter(|c| {
            c.conrelid == attr.attrelid
                && c.contype == ConType::NotNull
                && c.conkey == [attr.attnum]
        });
        let Some(first) = constraints.next() else {
            return true;
        };
        first.convalidated || constraints.any(|c| c.convalidated)
    }

    /// Run the `pg_sanity` mirror in database `name` — created afresh,
    /// dropped afterwards, used by one catalog at a time across the test
    /// processes — instead of a scratch database of its own: for an
    /// extension that installs in one database only (pg_cron, in
    /// `cron.database_name`). Call it before the first migration. A no-op
    /// without the `pg_sanity` feature.
    pub fn pg_sanity_database(&mut self, name: &str) {
        #[cfg(feature = "pg_sanity")]
        {
            assert!(
                self.pg_sanity
                    .as_ref()
                    .is_none_or(|cell| cell.get().is_none()),
                "pg_sanity_database must be called before the mirror starts"
            );
            self.pg_sanity_database = Some(name.to_owned());
        }
        #[cfg(not(feature = "pg_sanity"))]
        let _ = name;
    }

    pub fn skip_pg_sanity(&mut self) {
        #[cfg(feature = "pg_sanity")]
        {
            self.pg_sanity_skip = true;
        }
        // What the mirror must not run, the migration oracle must not
        // replay either.
        #[cfg(feature = "record_corpus")]
        {
            self.corpus_migrations_skip = true;
        }
    }

    /// Apply migrations as the migration runner does, with its
    /// `use_transaction` setting: a wrapped migration runs in an explicit
    /// transaction block — savepoints work, statements that can't run in a
    /// block fail — while one the runner doesn't wrap (`use_transaction`
    /// off, or `-- no-transaction` on its first line) runs one statement at
    /// a time, each committing on its own. Without this call, a migration
    /// runs as one bare simple query.
    pub fn set_migrations_use_transaction(&mut self, use_transaction: bool) {
        self.migration_runner = Some(use_transaction);
    }

    /// A copy of the catalog to roll back to: the state a transaction or a
    /// savepoint started from.
    pub(crate) fn snapshot(&self) -> Box<PgCatalog> {
        Box::new(self.clone())
    }

    /// Roll the catalog back to `snapshot` (ROLLBACK, ROLLBACK TO
    /// SAVEPOINT, a failed statement). What isn't transactional stays: the
    /// OID counter (PG never hands an OID out twice), the session's
    /// prepared statements and cursors (the transaction closes cursors
    /// itself, see [`crate::ddl::cursors`]), and the state of the
    /// statement being applied and of the sanity mirror.
    pub(crate) fn roll_back_to(&mut self, snapshot: &PgCatalog) {
        let next_oid = self.next_oid;
        let prepared_statements = std::mem::take(&mut self.prepared_statements);
        let cursors = std::mem::take(&mut self.cursors);
        let statement_sql = self.statement_sql.take();
        let in_migration = self.in_migration;
        let installing_extension = self.installing_extension.take();
        #[cfg(feature = "pg_sanity")]
        let (tainted, skip) = (self.pg_sanity_tainted, self.pg_sanity_skip);
        *self = snapshot.clone();
        self.next_oid = next_oid.max(self.next_oid);
        self.prepared_statements = prepared_statements;
        self.cursors = cursors;
        self.statement_sql = statement_sql;
        self.in_migration = in_migration;
        self.installing_extension = installing_extension;
        #[cfg(feature = "pg_sanity")]
        {
            self.pg_sanity_tainted = tainted;
            self.pg_sanity_skip = skip;
        }
    }
}

// ─── PG sanity sanity check (feature-gated) ───────────────────────────────────

/// Quick check: does `sql` contain any `CREATE/ALTER/DROP EXTENSION`
/// statement? Such a migration may install an extension the mirror's server
/// doesn't ship, which then taints the catalog. We parse via
/// `typedpg_pg_query` (cheap — `apply_sql_to` parses anyway) and inspect the AST so
/// a column or identifier named `extension` doesn't cause a false skip.
#[cfg(feature = "pg_sanity")]
fn sql_touches_extension(sql: &str) -> bool {
    use typedpg_pg_query::ast;
    let Ok(parsed) = typedpg_pg_query::parse(sql) else {
        return false;
    };
    parsed.tree.stmts.iter().any(|raw| {
        let Some(stmt) = raw.stmt.as_ref() else {
            return false;
        };
        match stmt {
            ast::Node::CreateExtensionStmt(_) | ast::Node::AlterExtensionStmt(_) => true,
            ast::Node::DropStmt(d) => {
                d.remove_type == typedpg_pg_query::ast::ObjectType::ObjectExtension
            }
            _ => false,
        }
    })
}

#[cfg(feature = "pg_sanity")]
impl PgCatalog {
    /// Lazily spawn the PG sanity mirror and run `f` against it. No-op if the
    /// catalog was built via [`PgCatalog::from_seed`] (where there's no
    /// reproducible live state).
    fn with_pg_sanity<R>(
        &self,
        f: impl FnOnce(&mut crate::pg_sanity::PgSanityServer) -> R,
    ) -> Option<R> {
        let cell = self.pg_sanity.as_ref()?;
        let mutex = cell.get_or_init(|| {
            let server = crate::pg_sanity::PgSanityServer::spawn_in(
                self.pg_sanity_database
                    .as_deref()
                    .or(self.session_identity.database()),
            )
            .unwrap_or_else(|e| panic!("pg_sanity: {e}"));
            std::sync::Mutex::new(server)
        });
        let mut guard = mutex.lock().expect("pg_sanity: pg sanity mutex poisoned");
        // The mirror runs migrations as the analyzer does.
        guard.migration_runner = self.migration_runner;
        Some(f(&mut guard))
    }

    /// The mirror's server catalog — its user rows, normalized as the
    /// catalog oracle compares them, one line each — or `None` without a
    /// mirror (the extension oracle compares two server states with it).
    pub fn pg_sanity_server_catalog(&self) -> Option<Vec<String>> {
        if self.pg_sanity_tainted {
            return None;
        }
        self.with_pg_sanity(|server| server.server_catalog_lines(self))
    }

    fn run_pg_sanity_apply_check(&self, sql: &str, result: &Result<(), DdlError>) {
        let roles = self.created_roles();
        self.with_pg_sanity::<()>(|server| {
            server.remember_roles(&roles);
            server.assert_apply_matches(sql, result);
            if result.is_ok() {
                server.assert_privileges_match(self);
                server.check_catalog_state(self);
            }
        });
    }

    /// [`Self::run_pg_sanity_apply_check`] for a migration that touches an
    /// extension: one the server doesn't ship taints the catalog, and every
    /// later mirror call is skipped.
    fn run_pg_sanity_extension_apply_check(&mut self, sql: &str, result: &Result<(), DdlError>) {
        let roles = self.created_roles();
        match self.with_pg_sanity(|server| {
            server.remember_roles(&roles);
            let divergence = server.compare_extension_apply_matches(sql, result);
            if result.is_ok() && matches!(divergence, Some(None)) {
                server.assert_privileges_match(self);
                server.check_catalog_state(self);
            }
            divergence
        }) {
            Some(Some(Some(divergence))) => panic!("{}", divergence.message),
            Some(None) => self.pg_sanity_tainted = true,
            Some(Some(None)) | None => {}
        }
    }

    fn run_pg_sanity_role_check(
        &self,
        analysis_sql: &str,
        role: &str,
        result: &Result<AnalyzedQuery, AnalyzeError>,
    ) {
        self.with_pg_sanity::<()>(|server| server.assert_role_matches(analysis_sql, role, result));
    }

    #[cfg(feature = "pg_sanity")]
    fn run_pg_sanity_analyze_check(
        &self,
        analysis_sql: &str,
        result: &Result<AnalyzedQuery, AnalyzeError>,
    ) {
        let finite_params = self.finite_param_oids();
        self.with_pg_sanity::<()>(|server| {
            server.assert_analyze_matches(self, analysis_sql, result, &finite_params)
        });
    }

    /// Run the simplification oracle on `rewritten` as if the analyzer had
    /// sent it for `written` (both without spreads): the mirror's
    /// divergence, if any. For testing the oracle itself with rewrites no
    /// rule would make.
    #[cfg(feature = "pg_sanity")]
    pub fn pg_sanity_check_rewrite(
        &self,
        written: &str,
        rewritten: &str,
    ) -> Option<crate::pg_sanity::Divergence> {
        let (analysis_sql, result) = self.analyze_with_sql(written);
        let mut ours = result.expect("the written query must analyze");
        ours.simplifications = vec![crate::simplify::AppliedSimplification {
            rule: crate::simplify::Rule::NotIn,
            original_sql: analysis_sql.clone(),
        }];
        ours.sql = rewritten.to_owned();
        let finite = self.finite_param_oids();
        self.with_pg_sanity(|server| server.check_rewrite(self, &analysis_sql, &ours, &finite))
            .flatten()
    }

    /// Run the lint oracle's `probes` (see [`crate::LintProbe`]) for the
    /// query whose analyzed text is `analysis_sql` (a [`QueryView::sql`])
    /// and analysis `analyzed`: one result per probe. Every probe is
    /// inconclusive without a live mirror.
    #[cfg(feature = "pg_sanity")]
    pub fn pg_sanity_lint_probes(
        &self,
        analysis_sql: &str,
        analyzed: &AnalyzedQuery,
        probes: &[crate::LintProbe],
    ) -> Vec<crate::LintProbeResult> {
        let none =
            |why: &str| vec![crate::LintProbeResult::Inconclusive(why.to_owned()); probes.len()];
        if self.pg_sanity_tainted || self.pg_sanity_skip {
            return none("the catalog has no live mirror");
        }
        let finite = self.finite_param_oids();
        self.with_pg_sanity(|server| {
            server.lint_probes(self, analysis_sql, analyzed, probes, &finite)
        })
        .unwrap_or_else(|| none("the catalog has no live mirror"))
    }

    /// Run the role oracle on `analysis` as if the analyzer had produced it
    /// for `sql` run as `role`: the mirror's divergence, if any. For testing
    /// the oracle itself with analyses no analyzer would produce.
    #[cfg(feature = "pg_sanity")]
    pub fn pg_sanity_check_role_analysis(
        &self,
        sql: &str,
        role: &str,
        analysis: &AnalyzedQuery,
    ) -> Option<crate::pg_sanity::Divergence> {
        let (analysis_sql, _) = self.analyze_as_with_sql(sql, role);
        self.with_pg_sanity(|server| {
            server.compare_role_matches(&analysis_sql, role, &Ok(analysis.clone()))
        })
        .flatten()
    }

    /// Run the mirror's checks of a query (the nullability oracle's
    /// included) on `analysis` as if the analyzer had produced it for
    /// `sql`: the divergence, if any. For testing the oracle itself with
    /// analyses no analyzer would produce (a column forged NOT NULL).
    #[cfg(feature = "pg_sanity")]
    pub fn pg_sanity_check_analysis(
        &self,
        sql: &str,
        analysis: &AnalyzedQuery,
    ) -> Option<crate::pg_sanity::Divergence> {
        let (analysis_sql, _) = self.analyze_with_sql(sql);
        let finite = self.finite_param_oids();
        self.with_pg_sanity(|server| {
            server.compare_analyze_matches(self, &analysis_sql, &Ok(analysis.clone()), &finite)
        })
        .flatten()
    }

    /// The nullability oracle's counters so far (what
    /// `$TYPEDPG_SOUNDNESS_STATS` gets when the mirror drops), or `None`
    /// without a live mirror.
    #[cfg(feature = "pg_sanity")]
    pub fn pg_sanity_soundness_stats(&self) -> Option<crate::pg_sanity::SoundnessStats> {
        if self.pg_sanity_tainted || self.pg_sanity_skip {
            return None;
        }
        self.with_pg_sanity(|server| server.soundness_stats())
    }

    /// Analyze `sql` and cross-check the result against the embedded PG
    /// sanity mirror **without panicking** on divergence. Returns the
    /// analyzer's own result alongside an optional [`Divergence`] describing
    /// the first disagreement with PG (`None` when they agree, or when this
    /// catalog has no live mirror — e.g. built via [`PgCatalog::from_seed`]).
    ///
    /// This is the entry point the differential fuzzer drives: unlike
    /// [`PgCatalog::analyze`], it lets the caller collect many findings
    /// instead of aborting on the first. The schema stays in sync with the
    /// mirror exactly as it does for `analyze`, because both go through the
    /// same `apply_sql` path.
    pub fn analyze_checked(
        &self,
        sql: &str,
    ) -> (
        Result<AnalyzedQuery, AnalyzeError>,
        Option<crate::pg_sanity::Divergence>,
    ) {
        let (analysis_sql, result) = self.analyze_with_sql(sql);
        if self.pg_sanity_tainted || self.pg_sanity_skip {
            return (result, None);
        }
        let divergence = self
            .with_pg_sanity(|server| {
                server.compare_analyze_matches(
                    self,
                    &analysis_sql,
                    &result,
                    &self.finite_param_oids(),
                )
            })
            .flatten();
        (result, divergence)
    }

    /// Apply DDL and cross-check against the mirror **without panicking** —
    /// the non-aborting counterpart of [`PgCatalog::apply_sql`], mirroring
    /// [`PgCatalog::analyze_checked`]. Lets the differential fuzzer drive
    /// randomized schema DDL: a clean `(Ok, None)` means analyzer and PG agree
    /// (and both now hold the new schema); any [`Divergence`] is a DDL bug.
    ///
    /// NOTE: on a divergence the analyzer's catalog and the mirror may have
    /// applied different amounts of the batch — callers that keep fuzzing
    /// should rebuild a fresh catalog rather than reuse this one.
    pub fn apply_sql_checked(
        &mut self,
        sql: &str,
    ) -> (Result<(), DdlError>, Option<crate::pg_sanity::Divergence>) {
        let result = crate::ddl::apply_migration(self, sql).map_err(|failure| failure.error);
        if self.pg_sanity_tainted || self.pg_sanity_skip {
            return (result, None);
        }
        let divergence = if sql_touches_extension(sql) {
            match self.with_pg_sanity(|server| server.compare_extension_apply_matches(sql, &result))
            {
                Some(Some(divergence)) => divergence,
                Some(None) => {
                    self.pg_sanity_tainted = true;
                    None
                }
                None => None,
            }
        } else {
            self.with_pg_sanity(|server| server.compare_apply_matches(sql, &result))
                .flatten()
        };
        (result, divergence)
    }
}

// ─── DDL mutation helpers ──────────────────────────────────────────────────
//
// These keep the rows + name indexes in sync. DDL handlers should use them
// rather than writing the HashMaps directly.

impl PgCatalog {
    // Schema changes re-resolve the textual search_path: a path entry may
    // name a schema that only now exists (or no longer does).
    pub(crate) fn insert_pg_namespace(&mut self, row: PgNamespace) {
        self.namespace_by_name.insert(row.nspname.clone(), row.oid);
        self.pg_namespace.insert(row.oid, row);
        self.refresh_search_path();
    }

    pub(crate) fn remove_pg_namespace(&mut self, oid: PgNamespaceOid) -> Option<PgNamespace> {
        let row = self.pg_namespace.remove(&oid)?;
        self.namespace_by_name.remove(&row.nspname);
        self.acls
            .forget_object(crate::ddl::acl::AclObject::Schema(oid));
        // `ALTER DEFAULT PRIVILEGES IN SCHEMA` entries depend on the schema.
        self.acls.forget_schema_defaults(oid);
        // Its publications' FOR TABLES IN SCHEMA entries
        // (pg_publication_namespace, an auto dependency) go, however the
        // schema goes; the publications stay.
        for publication in &mut self.publications {
            publication.forget_schema(oid);
        }
        self.refresh_search_path();
        Some(row)
    }

    pub(crate) fn rename_pg_namespace(&mut self, oid: PgNamespaceOid, new_name: String) {
        if let Some(row) = self.pg_namespace.get_mut(&oid) {
            self.namespace_by_name.remove(&row.nspname);
            row.nspname = new_name.clone();
            self.namespace_by_name.insert(new_name, oid);
        }
        self.refresh_search_path();
    }

    pub(crate) fn insert_pg_type(&mut self, row: PgType) {
        let oid = row.oid;
        self.type_by_qname
            .insert((row.typnamespace, row.typname.clone()), oid);
        self.pg_type.insert(oid, row);
        // The creation hooks set the exact owner; this catches the type rows
        // internal DDL inserts without one (a range's array, a domain's).
        let object = crate::ddl::acl::AclObject::Type(oid);
        if !self.acls.has_owner(object) {
            let owner = crate::ddl::roles::current_role(self);
            self.set_object_owner(object, owner);
        }
    }

    pub(crate) fn remove_pg_type(&mut self, oid: PgTypeOid) -> Option<PgType> {
        self.acls
            .forget_object(crate::ddl::acl::AclObject::Type(oid));
        let row = self.pg_type.remove(&oid)?;
        self.type_by_qname
            .remove(&(row.typnamespace, row.typname.clone()));
        // Tear down dependent enum labels / range subtype / cast pairs and
        // pg_depend rows that named this type.
        self.pg_enum.remove(&oid);
        self.pg_range.remove(&oid);
        self.domain_constraints.remove(&oid);
        self.domain_defaults.remove(&oid);
        self.domain_default_exprs.remove(&oid);
        self.domain_default_sequence_perms.remove(&oid);
        Some(row)
    }

    pub(crate) fn rename_pg_type(
        &mut self,
        oid: PgTypeOid,
        new_name: String,
        new_nspoid: PgNamespaceOid,
    ) {
        if let Some(row) = self.pg_type.get_mut(&oid) {
            let old_key = (row.typnamespace, row.typname.clone());
            row.typname = new_name.clone();
            row.typnamespace = new_nspoid;
            self.type_by_qname.remove(&old_key);
            self.type_by_qname.insert((new_nspoid, new_name), oid);
        }
    }

    pub(crate) fn insert_pg_class(&mut self, row: PgClass) {
        self.class_by_qname
            .insert((row.relnamespace, row.relname.clone()), row.oid);
        self.pg_class.insert(row.oid, row);
    }

    pub(crate) fn remove_pg_class(&mut self, oid: PgClassOid) -> Option<PgClass> {
        self.acls
            .forget_object(crate::ddl::acl::AclObject::Relation(oid));
        self.acls.forget_columns_of(oid);
        self.attr_default_types
            .retain(|(relid, _), _| *relid != oid);
        self.generated_refs.retain(|(relid, _), _| *relid != oid);
        self.attr_default_exprs
            .retain(|(relid, _), _| *relid != oid);
        self.replica_identity_indexes
            .retain(|table, index| *table != oid && *index != oid);
        self.replica_identity_kinds.remove(&oid);
        self.user_catalog_tables.remove(&oid);
        self.partition_keys.remove(&oid);
        self.triggers.remove(&oid);
        self.policies.remove(&oid);
        self.rules.remove(&oid);
        self.view_updatability.remove(&oid);
        self.view_references.remove(&oid);
        self.typed_tables.remove(&oid);
        self.row_security.remove(&oid);
        self.force_row_security.remove(&oid);
        self.ri_triggers_ever_disabled.remove(&oid);
        self.clustered_indexes.remove(&oid);
        self.clustered_indexes.retain(|_, index| *index != oid);
        self.statistics.retain(|s| s.relid != oid);
        self.index_access_methods.remove(&oid);
        self.index_parents.remove(&oid);
        self.nonimmediate_indexes.remove(&oid);
        self.invalid_indexes.remove(&oid);
        self.index_keys.remove(&oid);
        self.index_attnames.remove(&oid);
        self.relcache_index_attnames.remove(&oid);
        self.indexes_with_new_relfilenode.remove(&oid);
        self.sequence_params.remove(&oid);
        self.foreign_data.forget_relation(oid);
        self.relpersistence.remove(&oid);
        self.toast_tables.remove(&oid);
        self.toast_rewrites.remove(&oid);
        self.security_barrier_views.remove(&oid);
        self.security_invoker_views.remove(&oid);
        self.view_access.remove(&oid);
        self.check_option_views.remove(&oid);
        self.cascaded_check_option_views.remove(&oid);
        self.default_sequence_perms
            .retain(|(relid, _), _| *relid != oid);
        self.attr_storage.retain(|(relid, _), _| *relid != oid);
        self.attnum_high_water.remove(&oid);
        self.attr_compression.retain(|(relid, _), _| *relid != oid);
        self.uncertain_collations.retain(|(relid, _)| *relid != oid);
        for p in &mut self.publications {
            p.forget_relation(oid);
        }
        self.index_parents.retain(|_, parent| *parent != oid);
        self.partition_specs.remove(&oid);
        self.partition_key_attrs.remove(&oid);
        self.partition_key_whole_row.remove(&oid);
        self.partition_key_exprs.remove(&oid);
        self.partition_bounds.remove(&oid);
        let row = self.pg_class.remove(&oid)?;
        self.class_by_qname
            .remove(&(row.relnamespace, row.relname.clone()));
        self.pg_attribute.remove(&oid);
        Some(row)
    }

    pub(crate) fn rename_pg_class(
        &mut self,
        oid: PgClassOid,
        new_name: String,
        new_nspoid: PgNamespaceOid,
    ) {
        if let Some(row) = self.pg_class.get_mut(&oid) {
            let old_key = (row.relnamespace, row.relname.clone());
            row.relname = new_name.clone();
            row.relnamespace = new_nspoid;
            self.class_by_qname.remove(&old_key);
            self.class_by_qname.insert((new_nspoid, new_name), oid);
        }
    }

    pub(crate) fn insert_pg_attribute(&mut self, attr: PgAttribute) {
        let high = self.attnum_high_water.entry(attr.attrelid).or_insert(0);
        *high = (*high).max(attr.attnum);
        let attrs = self.pg_attribute.entry(attr.attrelid).or_default();
        attrs.push(attr);
        attrs.sort_by_key(|a| a.attnum);
    }

    pub(crate) fn insert_pg_enum(&mut self, row: PgEnum) {
        let labels = self.pg_enum.entry(row.enumtypid).or_default();
        labels.push(row);
        labels.sort_by(|a, b| {
            a.enumsortorder
                .partial_cmp(&b.enumsortorder)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    pub(crate) fn insert_pg_range(&mut self, row: PgRange) {
        self.pg_range.insert(row.rngtypid, row);
    }

    pub(crate) fn insert_pg_proc(&mut self, row: PgProc) {
        let oid = row.oid;
        self.proc_by_qname
            .entry((row.pronamespace, row.proname.clone()))
            .or_default()
            .push(oid);
        self.pg_proc.insert(oid, row);
        // The creation hooks set the exact owner and ACL; this catches the
        // routines internal DDL inserts (range constructors, casts).
        let object = crate::ddl::acl::AclObject::Function(oid);
        if !self.acls.has_owner(object) {
            let owner = crate::ddl::roles::current_role(self);
            self.set_object_owner(object, owner);
        }
    }

    /// Forget what the inlinable bodies resolved to: a DDL statement may
    /// change what their names resolve to.
    pub(crate) fn forget_inline_body_trust(&mut self) {
        if self.relation_checks.lock().is_ok_and(|c| !c.is_empty()) {
            self.relation_checks = Default::default();
        }
        if self.inline_body_trust.values().any(|t| t.get().is_some()) {
            for t in self.inline_body_trust.values_mut() {
                *t = std::sync::OnceLock::new();
            }
        }
    }

    /// The migrations' routines may have been redefined by code the
    /// analyzer couldn't follow (see [`crate::ddl::uncertain`]): nothing is
    /// inferred from their bodies any more — not inlined, not followed by
    /// a `CALL`, not checked for the privileges they need — as for a
    /// routine in a language the analyzer doesn't read.
    pub(crate) fn forget_user_routine_bodies(&mut self) {
        let end = self.seed_oid_end;
        let user = |oid: &PgProcOid| oid.get() >= end;
        if self.inline_sql_bodies.keys().any(user) {
            self.inline_sql_bodies.retain(|oid, _| !user(oid));
        }
        if self.inline_body_trust.keys().any(user) {
            self.inline_body_trust.retain(|oid, _| !user(oid));
        }
        if self.routine_bodies.keys().any(user) {
            self.routine_bodies.retain(|oid, _| !user(oid));
        }
    }

    pub(crate) fn remove_pg_proc(&mut self, oid: PgProcOid) -> Option<PgProc> {
        self.acls
            .forget_object(crate::ddl::acl::AclObject::Function(oid));
        // A family's soft members go with their function (DEPENDENCY_AUTO).
        let object = crate::oid::PgGenericOid::from_nonzero(oid.into_nonzero());
        self.family_members
            .retain(|m| !(m.is_func && m.object == object && m.hard_owner.is_none()));
        self.inline_sql_bodies.remove(&oid);
        self.procs_with_config.remove(&oid);
        self.routine_bodies.remove(&oid);
        self.inline_body_trust.remove(&oid);
        self.proc_default_procs.remove(&oid);
        self.routine_defaults.remove(&oid);
        self.sql_function_defs.remove(&oid);
        let row = self.pg_proc.remove(&oid)?;
        if let Some(v) = self
            .proc_by_qname
            .get_mut(&(row.pronamespace, row.proname.clone()))
        {
            v.retain(|&o| o != oid);
            if v.is_empty() {
                self.proc_by_qname
                    .remove(&(row.pronamespace, row.proname.clone()));
            }
        }
        self.pg_aggregate.remove(&oid);
        Some(row)
    }

    pub(crate) fn rename_pg_proc(
        &mut self,
        oid: PgProcOid,
        new_name: String,
        new_nspoid: PgNamespaceOid,
    ) {
        if let Some(row) = self.pg_proc.get_mut(&oid) {
            let old_key = (row.pronamespace, row.proname.clone());
            row.proname = new_name.clone();
            row.pronamespace = new_nspoid;
            if let Some(v) = self.proc_by_qname.get_mut(&old_key) {
                v.retain(|&o| o != oid);
                if v.is_empty() {
                    self.proc_by_qname.remove(&old_key);
                }
            }
            self.proc_by_qname
                .entry((new_nspoid, new_name))
                .or_default()
                .push(oid);
        }
    }

    pub(crate) fn insert_pg_aggregate(&mut self, row: PgAggregate) {
        self.pg_aggregate.insert(row.aggfnoid, row);
    }

    pub(crate) fn insert_pg_operator(&mut self, row: PgOperator) {
        self.operator_by_qname
            .entry((row.oprnamespace, row.oprname.clone()))
            .or_default()
            .push(row.oid);
        self.pg_operator.insert(row.oid, row);
    }

    /// ALTER OPERATOR ... SET SCHEMA: operator `oid` now lives in `nsoid`.
    pub(crate) fn move_pg_operator(&mut self, oid: PgOperatorOid, nsoid: PgNamespaceOid) {
        let Some(row) = self.pg_operator.get_mut(&oid) else {
            return;
        };
        let old = (row.oprnamespace, row.oprname.clone());
        row.oprnamespace = nsoid;
        let new = (nsoid, row.oprname.clone());
        if let Some(v) = self.operator_by_qname.get_mut(&old) {
            v.retain(|&o| o != oid);
            if v.is_empty() {
                self.operator_by_qname.remove(&old);
            }
        }
        self.operator_by_qname.entry(new).or_default().push(oid);
    }

    pub(crate) fn remove_pg_operator(&mut self, oid: PgOperatorOid) -> Option<PgOperator> {
        // A family's soft members go with their operator (DEPENDENCY_AUTO).
        let object = crate::oid::PgGenericOid::from_nonzero(oid.into_nonzero());
        self.family_members
            .retain(|m| !(!m.is_func && m.object == object && m.hard_owner.is_none()));
        let row = self.pg_operator.remove(&oid)?;
        if let Some(v) = self
            .operator_by_qname
            .get_mut(&(row.oprnamespace, row.oprname.clone()))
        {
            v.retain(|&o| o != oid);
            if v.is_empty() {
                self.operator_by_qname
                    .remove(&(row.oprnamespace, row.oprname.clone()));
            }
        }
        Some(row)
    }

    pub(crate) fn insert_pg_cast(&mut self, row: PgCast) {
        self.cast_by_pair
            .insert((row.castsource, row.casttarget), row.oid);
        self.pg_cast.insert(row.oid, row);
    }

    /// The `pg_cast` row for `source → target`, for the commands naming a
    /// cast (DROP CAST, COMMENT ON CAST).
    pub(crate) fn catalog_cast(&self, source: PgTypeOid, target: PgTypeOid) -> Option<PgCastOid> {
        self.cast_by_pair.get(&(source, target)).copied()
    }

    pub(crate) fn remove_pg_cast(&mut self, oid: PgCastOid) -> Option<PgCast> {
        let row = self.pg_cast.remove(&oid)?;
        self.cast_by_pair.remove(&(row.castsource, row.casttarget));
        Some(row)
    }

    pub(crate) fn insert_pg_extension(&mut self, row: PgExtension) {
        self.extension_by_name.insert(row.extname.clone(), row.oid);
        self.pg_extension.insert(row.oid, row);
    }

    pub(crate) fn remove_pg_extension(&mut self, oid: PgExtensionOid) -> Option<PgExtension> {
        let row = self.pg_extension.remove(&oid)?;
        self.extension_by_name.remove(&row.extname);
        Some(row)
    }

    pub(crate) fn insert_pg_constraint(&mut self, row: PgConstraint) {
        self.pg_constraint.insert(row.oid, row);
    }

    pub(crate) fn remove_pg_constraints_of(&mut self, relid: PgClassOid) {
        self.pg_constraint.retain(|_, c| c.conrelid != relid);
    }

    /// Every index DDL builds goes through here: it depends on its key
    /// columns' operator classes. Code that changes a row's `indclass`
    /// afterwards calls [`crate::ddl::depend::record_index_opclasses`].
    pub(crate) fn insert_pg_index(&mut self, row: PgIndex) {
        let index = row.indexrelid;
        self.pg_index.insert(index, row);
        crate::ddl::depend::record_index_opclasses(self, index);
        // index_create: what its expressions and predicate refer to, for
        // every index (a constraint's too).
        crate::ddl::depend::record_index_expressions(self, index);
    }

    pub(crate) fn remove_pg_index(&mut self, indexrelid: PgClassOid) -> Option<PgIndex> {
        self.pg_index.remove(&indexrelid)
    }

    /// The `pg_rewrite` row whose OID is `oid` (for the catalog oracle).
    #[cfg(feature = "pg_sanity")]
    pub(crate) fn pg_rewrite_row(&self, oid: u32) -> Option<&PgRewrite> {
        self.pg_rewrite.values().find(|r| r.oid.get() == oid)
    }

    /// The `pg_rewrite` row of relation `relid`'s rule `name`.
    pub(crate) fn pg_rewrite_of(&self, relid: PgClassOid, name: &str) -> Option<&PgRewrite> {
        self.pg_rewrite
            .values()
            .find(|r| r.ev_class == relid && r.rulename == name)
    }

    pub(crate) fn insert_pg_rewrite(&mut self, row: PgRewrite) {
        self.pg_rewrite.insert(row.oid, row);
    }

    pub(crate) fn insert_pg_collation(&mut self, row: PgCollation) {
        self.collation_by_qname
            .insert((row.collnamespace, row.collname.clone()), row.oid);
        self.pg_collation.insert(row.oid, row);
    }

    pub(crate) fn remove_pg_collation(&mut self, oid: PgCollationOid) -> Option<PgCollation> {
        let row = self.pg_collation.remove(&oid)?;
        self.collation_by_qname
            .remove(&(row.collnamespace, row.collname.clone()));
        Some(row)
    }

    /// Resolve a collation name (with optional schema) against the catalog.
    /// Walks the search path when `schema` is `None`. Returns `None` for
    /// names that don't match any registered collation — callers surface
    /// this as PG's `collation "x" does not exist` error.
    pub fn resolve_collation(&self, schema: Option<&str>, name: &str) -> Option<&PgCollation> {
        let candidate_schemas: Vec<PgNamespaceOid> = if let Some(s) = schema {
            self.namespace_oid(s).into_iter().collect()
        } else {
            let mut v = Vec::new();
            if let Some(pg_oid) = self.namespace_oid("pg_catalog")
                && !self.search_path.contains(&pg_oid)
            {
                v.push(pg_oid);
            }
            v.extend(self.search_path.iter().copied());
            v
        };
        for nsoid in candidate_schemas {
            if let Some(&oid) = self.collation_by_qname.get(&(nsoid, name.to_owned())) {
                return self.pg_collation.get(&oid);
            }
        }
        None
    }

    /// Drop every `pg_rewrite` row attached to `relid`. Used by
    /// DROP TABLE / DROP VIEW so the rule body doesn't leak past the
    /// relation.
    pub(crate) fn remove_pg_rewrites_of(&mut self, relid: PgClassOid) {
        self.pg_rewrite.retain(|_, r| r.ev_class != relid);
    }

    /// Look up the SELECT body for a view (the `_RETURN` rule). Returns
    /// `None` for non-views or if the rule was never installed.
    pub fn view_body(&self, view_oid: PgClassOid) -> Option<&SerializedAst> {
        self.pg_rewrite.values().find_map(|r| {
            (r.ev_class == view_oid && r.rulename == "_RETURN").then_some(&r.ev_action)
        })
    }

    /// Drop every `pg_index` row whose `indrelid` is `relid` and return the
    /// indexrelids — callers tear down the matching `pg_class` rows
    /// afterwards.
    pub(crate) fn remove_pg_indexes_of(&mut self, relid: PgClassOid) -> Vec<PgClassOid> {
        let to_drop: Vec<PgClassOid> = self
            .pg_index
            .values()
            .filter(|i| i.indrelid == relid)
            .map(|i| i.indexrelid)
            .collect();
        for oid in &to_drop {
            self.pg_index.remove(oid);
        }
        to_drop
    }

    /// Add a `pg_depend` row by directly inserting the `PgDepend` value the
    /// caller built. Lets call sites use struct-update syntax for the common
    /// case (only `objid`/`refobjid` change between rows, the rest is fixed
    /// for a given DDL operation).
    pub(crate) fn add_dependency(&mut self, row: PgDepend) {
        self.pg_depend.push(row);
    }

    /// Drop every `pg_depend` row whose dependent is `(classid, objid)`.
    pub(crate) fn remove_dependencies_of(&mut self, classid: PgClassOid, objid: PgGenericOid) {
        self.pg_depend
            .retain(|d| !(d.classid == classid && d.objid == objid));
    }

    /// Drop every `pg_depend` row whose referenced object is `(refclassid,
    /// refobjid)`.
    pub(crate) fn remove_dependencies_on(
        &mut self,
        refclassid: PgClassOid,
        refobjid: PgGenericOid,
    ) {
        self.pg_depend
            .retain(|d| !(d.refclassid == refclassid && d.refobjid == refobjid));
    }
}

/// The built-in languages, for a seed that predates `pg_language`.
fn default_languages() -> HashMap<PgLanguageOid, PgLanguage> {
    [
        (INTERNAL_LANGUAGE, "internal", false),
        (C_LANGUAGE, "c", false),
        (SQL_LANGUAGE, "sql", true),
    ]
    .into_iter()
    .map(|(oid, name, trusted)| {
        (
            oid,
            PgLanguage {
                oid,
                lanname: name.to_owned(),
                lanispl: false,
                lanpltrusted: trusted,
                lanplcallfoid: None,
            },
        )
    })
    .collect()
}

/// PostgreSQL's boot value of `search_path`, for a seed that predates the
/// setting.
fn default_search_path() -> String {
    "\"$user\", public".to_owned()
}

/// The text, parse tree and offset map [`PgCatalog::analyze_parts_here`]
/// produced. The tree is absent only when the caller didn't need it (a
/// plain [`PgCatalog::analyze`] without spreads).
struct QueryAnalysis {
    sql: String,
    lex: crate::param::LexOutput,
    tree: Option<typedpg_pg_query::ParseResult>,
}

/// One statement of a migration, as [`MigrationObserver`] sees it.
pub struct MigrationStatement<'a> {
    /// The parsed statement.
    pub node: &'a typedpg_pg_query::ast::Node,
    /// The statement's byte range in the migration file's text: the
    /// `RawStmt`'s `stmt_location .. stmt_location + stmt_len`, or to the
    /// end of the file when `stmt_len` is 0. libpg_query starts it at the
    /// statement's first token: the whitespace and comments that lead into
    /// the statement are outside it.
    pub span: std::ops::Range<usize>,
}

/// Watches a migration as [`PgCatalog::apply_migration_observed`] applies it,
/// one statement at a time.
pub trait MigrationObserver {
    /// Runs before `statement` is applied: `catalog` is the state the
    /// statement will see.
    fn before(&mut self, catalog: &PgCatalog, statement: &MigrationStatement<'_>) {
        let _ = (catalog, statement);
    }

    /// Runs after `statement` was applied successfully: `catalog` is the
    /// state it left.
    fn after(&mut self, catalog: &PgCatalog, statement: &MigrationStatement<'_>) {
        let _ = (catalog, statement);
    }
}

/// What the analyzer proved about the two sides of one `= ANY` / `IN` or
/// `<> ALL` sublink (the `location` is an offset in [`QueryView::sql`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SublinkNullability {
    /// Some left-hand expression may be NULL.
    pub lhs_nullable: bool,
    /// Some output column of the subquery may be NULL.
    pub subquery_nullable: bool,
    /// Every comparison operator it resolved to is strict on the operands
    /// as written (its function and the implicit coercions of its
    /// operands): a NULL on either side makes that comparison NULL.
    pub operators_strict: bool,
}

/// What the analyzer proved about one `COALESCE` call (the `location` is an
/// offset in [`QueryView::sql`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoalesceFact {
    /// Per argument, in order: whether it may be NULL.
    pub args_nullable: Vec<bool>,
    /// Whether every argument's resolved type is the `COALESCE`'s result
    /// type or an untyped literal, so dropping arguments keeps the result
    /// type as long as one kept argument has it.
    pub args_share_result_type: bool,
    /// Per argument: whether its resolved type is exactly the result type
    /// (an untyped literal is not).
    pub args_typed_as_result: Vec<bool>,
}

thread_local! {
    /// Set while [`PgCatalog::query_view`] analyzes a query: the sublink
    /// nullability facts it records. A plain [`PgCatalog::analyze`] leaves
    /// it `None`, so it pays nothing.
    static SUBLINK_NULLABILITY: std::cell::RefCell<
        Option<HashMap<i32, SublinkNullability>>,
    > = const { std::cell::RefCell::new(None) };
    /// Set while [`PgCatalog::query_view`] analyzes a query: whether the
    /// argument of each `IS [NOT] NULL` test may be NULL, by the test's
    /// location. `None` outside `query_view`, like [`SUBLINK_NULLABILITY`].
    static NULL_TEST_ARG_NULLABLE: std::cell::RefCell<Option<HashMap<i32, bool>>> =
        const { std::cell::RefCell::new(None) };
    /// Set while [`PgCatalog::query_view`] analyzes a query: the facts of
    /// each `COALESCE` call, by its location. `None` outside `query_view`.
    static COALESCE_FACTS: std::cell::RefCell<Option<HashMap<i32, CoalesceFact>>> =
        const { std::cell::RefCell::new(None) };
    /// Set while [`PgCatalog::query_view`] analyzes a query: whether each
    /// explicit cast, by its location, changes nothing (see
    /// [`note_cast_redundant`]). `None` outside `query_view`.
    static REDUNDANT_CASTS: std::cell::RefCell<Option<HashMap<i32, bool>>> =
        const { std::cell::RefCell::new(None) };
    /// Set while [`PgCatalog::query_view`] analyzes a query: whether the
    /// omitted ELSE of each `CASE`, by its location, may be the result
    /// (see [`note_case_else_reachable`]). `None` outside `query_view`.
    static CASE_ELSE_REACHABLE: std::cell::RefCell<Option<HashMap<i32, bool>>> =
        const { std::cell::RefCell::new(None) };
}

/// What one column reference resolved to (its `location` is an offset in
/// [`QueryView::sql`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRefBinding {
    /// Whether the reference bound to a FROM entry of an enclosing query
    /// level (a correlated outer reference, or a `LATERAL` item's
    /// reference to the items on its left) rather than one of its own
    /// level. AND-merged when the reference is inferred more than once.
    pub outer: bool,
    /// The name of the FROM entry it bound to (its alias, or the
    /// relation's name). `None` when the entry has no name a query can
    /// write (a join's merged `USING` columns, an unaliased subquery) or
    /// when two inferences of the reference disagree.
    pub source: Option<String>,
}

/// The facts [`collecting_lint_facts`] gathers.
#[derive(Default)]
struct LintFacts {
    column_ref_bindings: HashMap<i32, ColumnRefBinding>,
    case_condition_not_null: HashMap<i32, bool>,
    condition_facts: HashMap<i32, Option<crate::condition::ConditionFact>>,
    nullified_joins: HashMap<i32, Option<Vec<NullifiedJoin>>>,
    case_when_reached: HashMap<i32, bool>,
    case_when_passed: HashMap<i32, bool>,
    count_arg_nullable: HashMap<i32, bool>,
    null_test_settled: HashMap<i32, bool>,
    column_ref_single_value: HashMap<i32, bool>,
    writes: Vec<crate::condition::WriteStatement>,
    /// The indexes in `writes` of the statements being analyzed, innermost
    /// last.
    open_writes: Vec<usize>,
    relation_uses: Vec<(PgClassOid, char)>,
    delete_bases: Vec<(PgClassOid, PgClassOid)>,
    relations_at: HashMap<i32, RelationAt>,
}

/// What a table reference of a query — a `RangeVar` in FROM, a JOIN, a
/// sublink or a CTE body, or a data-modifying statement's target —
/// resolved to (see [`QueryView::relation_of`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationRef {
    /// A relation of the catalog (a table, view, materialized view, ...),
    /// found along the search path the query was analyzed with.
    Relation(PgClassOid),
    /// A `WITH` query of the statement, whose name hides a relation's.
    Cte,
}

/// A recorded [`RelationRef`], with the name the reference was written
/// with (`catalog`, `schema`, `relation`): a reference at the same
/// location of another text (a view's stored query, a function body)
/// can't pass for the query's own.
#[derive(Debug, Clone)]
struct RelationAt {
    name: (String, String, String),
    /// `None` when two recordings at the location disagree.
    target: Option<RelationRef>,
}

/// While alive, the data-modifying statement [`note_write_statement`]
/// recorded is being analyzed: the values written go to it.
pub(crate) struct WriteStatementGuard(bool);

impl Drop for WriteStatementGuard {
    fn drop(&mut self) {
        if self.0 {
            LINT_FACTS.with(|facts| {
                if let Some(facts) = facts.borrow_mut().as_mut() {
                    facts.open_writes.pop();
                }
            });
        }
    }
}

/// Record that the query has a data-modifying statement, `command` on
/// relation `relid` (as the analyzer resolved it): while the guard lives,
/// the values written go to it (see [`note_written`]) — but those of a
/// data-modifying statement nested in it (a CTE), which go to that one.
/// `base`: the table a write through an automatically updatable view
/// stores its rows in (see [`crate::condition::WriteStatement::base`]),
/// computed only while the facts are collected.
#[must_use]
pub(crate) fn note_write_statement(
    command: crate::condition::WriteCommand,
    relid: PgClassOid,
    base: impl FnOnce() -> Option<crate::condition::WriteBase>,
) -> WriteStatementGuard {
    if !LINT_FACTS.with(|facts| facts.borrow().is_some()) {
        return WriteStatementGuard(false);
    }
    // (Before borrowing the facts: following the view may note some.)
    let base = base();
    LINT_FACTS.with(|facts| {
        let mut facts = facts.borrow_mut();
        let Some(facts) = facts.as_mut() else {
            return WriteStatementGuard(false);
        };
        facts.open_writes.push(facts.writes.len());
        facts.writes.push(crate::condition::WriteStatement {
            command,
            relid,
            columns: Vec::new(),
            rows: 1,
            base,
        });
        WriteStatementGuard(true)
    })
}

/// Record that the data-modifying statement being analyzed on `relid`
/// starts another target list (see [`crate::condition::WrittenColumn::row`]):
/// a VALUES row, an `INSERT … SELECT`'s output, a SET list, a MERGE
/// action's.
pub(crate) fn note_write_row(relid: PgClassOid) {
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut()
            && let Some(&open) = facts.open_writes.last()
            && let Some(statement) = facts.writes.get_mut(open)
            && statement.relid == relid
            && statement
                .columns
                .last()
                .is_some_and(|c| c.row + 1 == statement.rows)
        {
            statement.rows += 1;
        }
    });
}

/// Record that the data-modifying statement being analyzed writes
/// `value` into its column `column` (`update`: as an UPDATE's SET, an
/// `ON CONFLICT DO UPDATE SET` or a MERGE's `UPDATE SET`).
pub(crate) fn note_written(
    relid: PgClassOid,
    column: &str,
    update: bool,
    value: crate::condition::WrittenValue,
) {
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut()
            && let Some(&open) = facts.open_writes.last()
            && let Some(statement) = facts.writes.get_mut(open)
            && statement.relid == relid
        {
            statement.columns.push(crate::condition::WrittenColumn {
                column: column.to_owned(),
                update,
                row: statement.rows - 1,
                value,
            });
        }
    });
}

/// Record that the query runs command `cmd` on the rows of relation `relid`
/// (`r` reads them in FROM, `a` INSERT, `w` UPDATE, `d` DELETE).
pub(crate) fn note_relation_use(relid: PgClassOid, cmd: char) {
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut()
            && !facts.relation_uses.contains(&(relid, cmd))
        {
            facts.relation_uses.push((relid, cmd));
        }
    });
}

/// Record that the query deletes rows of `relid` and, when it is a view
/// automatically updatable down to a table for the delete, `base()`: that
/// table (see [`QueryView::delete_base`]), computed only while the facts
/// are collected.
pub(crate) fn note_delete_base(relid: PgClassOid, base: impl FnOnce() -> Option<PgClassOid>) {
    if !LINT_FACTS.with(|facts| facts.borrow().is_some()) {
        return;
    }
    // (Before borrowing the facts: following the view may note some.)
    let Some(base) = base() else {
        return;
    };
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut()
            && !facts.delete_bases.iter().any(|(view, _)| *view == relid)
        {
            facts.delete_bases.push((relid, base));
        }
    });
}

/// Record that the table reference `rv` resolved to `target`. A
/// recording that disagrees with one already made at the same location
/// (another text's reference there, or the same written differently)
/// leaves nothing known there. Nothing is recorded while the analysis
/// works on another text than the query's (a view's stored query, a
/// function body), whose locations are not the query's.
pub(crate) fn note_relation_at(rv: &typedpg_pg_query::ast::RangeVar, target: RelationRef) {
    if rv.location < 0 || crate::error::in_other_text() || crate::ddl::views::expanding_any_view() {
        return;
    }
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            let name = (
                rv.catalogname.clone(),
                rv.schemaname.clone(),
                rv.relname.clone(),
            );
            match facts.relations_at.entry(rv.location) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let fact = entry.get_mut();
                    if fact.name != name || fact.target != Some(target) {
                        fact.target = None;
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(RelationAt {
                        name,
                        target: Some(target),
                    });
                }
            }
        }
    });
}

/// [`note_relation_at`] for the target `rv` of an INSERT, UPDATE, DELETE
/// or MERGE, which is always the relation `relid` (a `WITH` query's name
/// never hides it).
pub(crate) fn note_target_relation(rv: &typedpg_pg_query::ast::RangeVar, relid: PgClassOid) {
    note_relation_at(rv, RelationRef::Relation(relid));
}

/// Record whether the argument of the `count(x)` call at `location` (the
/// call's) may be NULL. OR-merged with a fact already recorded there.
pub(crate) fn note_count_arg_nullable(location: i32, nullable: bool) {
    if location < 0 {
        return;
    }
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            *facts.count_arg_nullable.entry(location).or_insert(false) |= nullable;
        }
    });
}

/// Record whether the other `AND` arguments of the `WHERE`, `JOIN … ON` or
/// `HAVING` the `IS [NOT] NULL` test at `location` is an argument of prove
/// its argument non-NULL (see [`crate::nonnull::note_settled_null_tests`]).
/// AND-merged with a fact already recorded there.
pub(crate) fn note_null_test_settled(location: i32, settled: bool) {
    if location < 0 {
        return;
    }
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            *facts.null_test_settled.entry(location).or_insert(true) &= settled;
        }
    });
}

/// Whether a fact that reads what holds where an expression is evaluated
/// (its values' nullability and refinements) must not be recorded: the
/// select-list replay ([`crate::expr::in_target_replay`]) runs right
/// after FROM, before the `WHERE`'s facts are known, so what it reads is
/// weaker than the final pass's — which analyzes the same expressions
/// again, under those facts, and records them.
fn replaying_targets() -> bool {
    crate::expr::in_target_replay()
}

/// Record whether a row may take the branch of the `CASE` `WHEN` at
/// `location`: the `WHEN`s before it not TRUE and it TRUE, with what
/// holds there. OR-merged with a fact already recorded there; nothing is
/// recorded during the select-list replay ([`replaying_targets`]).
pub(crate) fn note_case_when_reached(location: i32, reached: bool) {
    if location < 0 || replaying_targets() {
        return;
    }
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            *facts.case_when_reached.entry(location).or_insert(false) |= reached;
        }
    });
}

/// Record whether a row may get past the `CASE` `WHEN` at `location`: it and every `WHEN` before it not TRUE, with what holds
/// there. OR-merged with a fact already recorded there; nothing is
/// recorded during the select-list replay ([`replaying_targets`]).
pub(crate) fn note_case_when_passed(location: i32, passed: bool) {
    if location < 0 || replaying_targets() {
        return;
    }
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            *facts.case_when_passed.entry(location).or_insert(false) |= passed;
        }
    });
}

/// Record whether the column reference at `location` holds one value,
/// the same as output, in every row it is read for (see
/// [`QueryView::column_ref_single_value`]). AND-merged with a fact already
/// recorded there; nothing is recorded during the select-list replay
/// ([`replaying_targets`]), which reads it before the `WHERE`'s facts.
pub(crate) fn note_column_ref_single_value(location: i32, single: bool) {
    if location < 0 || replaying_targets() {
        return;
    }
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            *facts
                .column_ref_single_value
                .entry(location)
                .or_insert(true) &= single;
        }
    });
}

/// An outer join a `WHERE` condition makes an inner one (see
/// [`QueryView::nullified_joins`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NullifiedJoin {
    /// The FROM entry on the join's nullable side the condition proves is
    /// never null-extended (its alias, or the relation's name).
    pub entry: String,
    /// The join's kind as written: `"LEFT"`, `"RIGHT"` or `"FULL"`.
    pub written: &'static str,
    /// The join's kind as it would behave without the condition: `"LEFT"`,
    /// `"RIGHT"` or `"FULL"` — `written`, unless a foreign key, an `ON
    /// true` to a row always there or a join above already reduced it (a
    /// `FULL JOIN` whose one side always finds a match behaves as a `LEFT`
    /// or `RIGHT` one).
    pub before: &'static str,
    /// What the condition leaves of it: `"INNER"`, `"LEFT"` or `"RIGHT"`.
    pub reduced: &'static str,
}

/// Record what the comparison or `IN` list at `location` was decided to
/// be (`None`: nothing), AND-merged with a fact already recorded there:
/// two inferences that disagree decide nothing. Nothing is recorded
/// during the select-list replay ([`replaying_targets`]).
pub(crate) fn note_condition_fact(location: i32, fact: Option<crate::condition::ConditionFact>) {
    if location < 0 || replaying_targets() {
        return;
    }
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            match facts.condition_facts.entry(location) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if entry.get() != &fact {
                        entry.insert(None);
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(fact);
                }
            }
        }
    });
}

/// Record the outer joins the `WHERE` conjunct at `location` makes inner
/// ones, AND-merged like [`note_condition_fact`].
pub(crate) fn note_nullified_joins(location: i32, joins: Vec<NullifiedJoin>) {
    if location < 0 {
        return;
    }
    let joins = (!joins.is_empty()).then_some(joins);
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            match facts.nullified_joins.entry(location) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if entry.get() != &joins {
                        entry.insert(None);
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(joins);
                }
            }
        }
    });
}

thread_local! {
    /// Set while [`PgCatalog::query_view`] analyzes a query: what the
    /// column references resolved to and whether each searched `CASE`'s
    /// `WHEN` condition is a plain boolean that is never NULL. `None`
    /// outside `query_view`.
    static LINT_FACTS: std::cell::RefCell<Option<LintFacts>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f`, an analysis of what the query's own already covers, recording
/// nothing for a lint: what one is told of an expression (a group's, a
/// row's) the other may not be.
pub(crate) fn without_lint_facts<R>(f: impl FnOnce() -> R) -> R {
    let lint = LINT_FACTS.take();
    let sublinks = SUBLINK_NULLABILITY.take();
    let null_tests = NULL_TEST_ARG_NULLABLE.take();
    let coalesces = COALESCE_FACTS.take();
    let casts = REDUNDANT_CASTS.take();
    let elses = CASE_ELSE_REACHABLE.take();
    let out = f();
    LINT_FACTS.set(lint);
    SUBLINK_NULLABILITY.set(sublinks);
    NULL_TEST_ARG_NULLABLE.set(null_tests);
    COALESCE_FACTS.set(coalesces);
    REDUNDANT_CASTS.set(casts);
    CASE_ELSE_REACHABLE.set(elses);
    out
}

/// Run `f`, collecting the column-binding and `CASE` condition facts it
/// records.
fn collecting_lint_facts<R>(f: impl FnOnce() -> R) -> (R, LintFacts) {
    let before = LINT_FACTS.with(|facts| facts.replace(Some(LintFacts::default())));
    let out = f();
    let collected = LINT_FACTS
        .with(|facts| facts.replace(before))
        .unwrap_or_default();
    (out, collected)
}

/// Whether [`note_column_ref_binding`] records anything: callers skip
/// working out a binding otherwise.
pub(crate) fn collecting_column_ref_bindings() -> bool {
    LINT_FACTS.with(|facts| facts.borrow().is_some())
}

/// Record that the column reference at `location` bound to the FROM entry
/// `source`, of an enclosing level when `outer`.
pub(crate) fn note_column_ref_binding(location: i32, outer: bool, source: &str) {
    if location < 0 {
        return;
    }
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            let source = (!crate::scope::is_hidden_alias(source)).then(|| source.to_owned());
            match facts.column_ref_bindings.entry(location) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let fact = entry.get_mut();
                    fact.outer &= outer;
                    if fact.source != source {
                        fact.source = None;
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(ColumnRefBinding { outer, source });
                }
            }
        }
    });
}

/// Record whether the `WHEN` condition at `location` (the `WHEN`
/// keyword's) of a searched `CASE` is of type `boolean` itself and never
/// NULL. AND-merged with a fact already recorded there; nothing is
/// recorded during the select-list replay ([`replaying_targets`]).
pub(crate) fn note_case_condition_not_null(location: i32, not_null: bool) {
    if location < 0 || replaying_targets() {
        return;
    }
    LINT_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            *facts
                .case_condition_not_null
                .entry(location)
                .or_insert(true) &= not_null;
        }
    });
}

/// Run `f`, collecting the redundant-cast and omitted-ELSE facts it
/// records.
fn collecting_redundant_casts<R>(
    f: impl FnOnce() -> R,
) -> ((R, HashMap<i32, bool>), HashMap<i32, bool>) {
    let before = REDUNDANT_CASTS.with(|facts| facts.replace(Some(HashMap::new())));
    let before_else = CASE_ELSE_REACHABLE.with(|facts| facts.replace(Some(HashMap::new())));
    let out = f();
    let collected = REDUNDANT_CASTS
        .with(|facts| facts.replace(before))
        .unwrap_or_default();
    let else_reachable = CASE_ELSE_REACHABLE
        .with(|facts| facts.replace(before_else))
        .unwrap_or_default();
    ((out, collected), else_reachable)
}

/// Record whether the omitted ELSE of the `CASE` at `location` may be its
/// result: no WHEN certainly folds to TRUE, and the constraints and the
/// conditions around it don't prove some WHEN true for every row.
/// OR-merged with a fact already recorded there; nothing is recorded
/// during the select-list replay ([`replaying_targets`]).
pub(crate) fn note_case_else_reachable(location: i32, reachable: bool) {
    if location < 0 || replaying_targets() {
        return;
    }
    CASE_ELSE_REACHABLE.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            *facts.entry(location).or_insert(false) |= reachable;
        }
    });
}

/// Record whether the explicit cast at `location` changes nothing: its
/// operand already has the target type and type modifier, so coerce_type
/// adds no node and the result is the operand itself. AND-merged with a
/// fact already recorded there (a site may be inferred more than once, and
/// a stored body's cast may share the offset).
pub(crate) fn note_cast_redundant(location: i32, redundant: bool) {
    if location < 0 {
        return;
    }
    REDUNDANT_CASTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            *facts.entry(location).or_insert(true) &= redundant;
        }
    });
}

/// Run `f`, collecting the sublink nullability facts it records.
fn collecting_sublink_nullability<R>(
    f: impl FnOnce() -> R,
) -> (R, HashMap<i32, SublinkNullability>) {
    let before = SUBLINK_NULLABILITY.with(|facts| facts.replace(Some(HashMap::new())));
    let out = f();
    let collected = SUBLINK_NULLABILITY
        .with(|facts| facts.replace(before))
        .unwrap_or_default();
    (out, collected)
}

/// Run `f`, collecting the `redundant_null_check` facts it records: per
/// `NullTest` location whether its argument may be NULL, and per `COALESCE`
/// location what its arguments are.
fn collecting_null_check_facts<R>(
    f: impl FnOnce() -> R,
) -> (R, HashMap<i32, bool>, HashMap<i32, CoalesceFact>) {
    let before_null = NULL_TEST_ARG_NULLABLE.with(|facts| facts.replace(Some(HashMap::new())));
    let before_coalesce = COALESCE_FACTS.with(|facts| facts.replace(Some(HashMap::new())));
    let out = f();
    let null_test = NULL_TEST_ARG_NULLABLE
        .with(|facts| facts.replace(before_null))
        .unwrap_or_default();
    let coalesce = COALESCE_FACTS
        .with(|facts| facts.replace(before_coalesce))
        .unwrap_or_default();
    (out, null_test, coalesce)
}

/// Record what an `= ANY` / `IN` or `<> ALL` sublink at `location`
/// compared, merging with any fact already recorded for it (a sublink may
/// be inferred more than once). Nothing is recorded during the select-list
/// replay ([`replaying_targets`]).
pub(crate) fn note_sublink_nullability(
    location: i32,
    lhs_nullable: bool,
    subquery_nullable: bool,
    operators_strict: bool,
) {
    if location < 0 || replaying_targets() {
        return;
    }
    SUBLINK_NULLABILITY.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            let fact = facts.entry(location).or_insert(SublinkNullability {
                lhs_nullable: false,
                subquery_nullable: false,
                operators_strict: true,
            });
            fact.lhs_nullable |= lhs_nullable;
            fact.subquery_nullable |= subquery_nullable;
            fact.operators_strict &= operators_strict;
        }
    });
}

/// Record whether the argument of the `IS [NOT] NULL` test at `location`
/// may be NULL, OR-merged with a fact already recorded there (a site may be
/// inferred more than once). Nothing is recorded during the select-list
/// replay ([`replaying_targets`]).
pub(crate) fn note_null_test_arg_nullable(location: i32, nullable: bool) {
    if location < 0 || replaying_targets() {
        return;
    }
    NULL_TEST_ARG_NULLABLE.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            *facts.entry(location).or_insert(false) |= nullable;
        }
    });
}

/// Record the facts of the `COALESCE` at `location`, merging with any
/// already recorded for it: argument nullability OR-merged per index, the
/// shared result type AND-merged. Nothing is recorded during the
/// select-list replay ([`replaying_targets`]).
pub(crate) fn note_coalesce_fact(
    location: i32,
    args_nullable: &[bool],
    args_typed_as_result: &[bool],
    args_share_result_type: bool,
) {
    if location < 0 || replaying_targets() {
        return;
    }
    COALESCE_FACTS.with(|facts| {
        if let Some(facts) = facts.borrow_mut().as_mut() {
            match facts.entry(location) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let fact = entry.get_mut();
                    if fact.args_nullable.len() != args_nullable.len() {
                        // One node has one argument list; keep the first
                        // fact if a different one was ever inferred.
                        return;
                    }
                    for (recorded, nullable) in fact.args_nullable.iter_mut().zip(args_nullable) {
                        *recorded |= *nullable;
                    }
                    for (recorded, typed) in fact
                        .args_typed_as_result
                        .iter_mut()
                        .zip(args_typed_as_result)
                    {
                        *recorded &= *typed;
                    }
                    fact.args_share_result_type &= args_share_result_type;
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(CoalesceFact {
                        args_nullable: args_nullable.to_vec(),
                        args_typed_as_result: args_typed_as_result.to_vec(),
                        args_share_result_type,
                    });
                }
            }
        }
    });
}

/// A query as the analyzer sees it, for tools that read its parse tree.
///
/// Returned by [`PgCatalog::query_view`]. Offsets in [`Self::sql`] are what
/// [`Self::tree`]'s `location` fields (and rules' spans) use;
/// [`Self::original_offset`] maps them back to the text the user wrote.
#[derive(Debug, Clone)]
pub struct QueryView {
    /// The text the analyzer worked on: `$name` parameters rewritten to
    /// `$n`, and spreads materialized as the sample row analysis uses.
    pub sql: String,
    /// The parse of [`Self::sql`].
    pub tree: typedpg_pg_query::ast::ParseResult,
    /// The analysis result, before any query simplification.
    pub analyzed: AnalyzedQuery,
    /// The offset map from [`Self::sql`] back to the original text.
    lex: crate::param::LexOutput,
    /// What the analyzer proved about each `= ANY` / `IN` sublink, by its
    /// location in [`Self::sql`].
    sublink_nullability: HashMap<i32, SublinkNullability>,
    /// Whether the argument of each `IS [NOT] NULL` test may be NULL, by the
    /// test's location in [`Self::sql`].
    null_test_arg_nullable: HashMap<i32, bool>,
    /// The facts of each `COALESCE` call, by its location in [`Self::sql`].
    coalesce_facts: HashMap<i32, CoalesceFact>,
    /// Whether each explicit cast changes nothing, by its location in
    /// [`Self::sql`].
    redundant_casts: HashMap<i32, bool>,
    /// Whether the omitted ELSE of each `CASE` may be its result, by its
    /// location in [`Self::sql`].
    case_else_reachable: HashMap<i32, bool>,
    /// What each column reference resolved to, by its location in
    /// [`Self::sql`].
    column_ref_bindings: HashMap<i32, ColumnRefBinding>,
    /// Whether each searched `CASE`'s `WHEN` condition is a plain boolean
    /// that is never NULL, by the `WHEN`'s location in [`Self::sql`].
    case_condition_not_null: HashMap<i32, bool>,
    /// The conversions of the expressions' values and the operators' types.
    type_facts: crate::type_facts::TypeFacts,
    /// The comparisons and `IN` lists proved always or never true, by
    /// location in [`Self::sql`].
    condition_facts: HashMap<i32, crate::condition::ConditionFact>,
    /// The outer joins each `WHERE` conjunct makes inner ones, by the
    /// conjunct's location in [`Self::sql`].
    nullified_joins: HashMap<i32, Vec<NullifiedJoin>>,
    /// Whether a row may take each `CASE` branch, by its `WHEN`'s
    /// location in [`Self::sql`].
    case_when_reached: HashMap<i32, bool>,
    /// Whether a row may get past each `CASE` `WHEN`, by its
    /// location in [`Self::sql`].
    case_when_passed: HashMap<i32, bool>,
    /// Whether the argument of each `count(x)` call may be NULL, by the
    /// call's location in [`Self::sql`].
    count_arg_nullable: HashMap<i32, bool>,
    /// Whether the other `AND` arguments of its condition settle each
    /// `IS [NOT] NULL` test, by the test's location in [`Self::sql`].
    null_test_settled: HashMap<i32, bool>,
    /// Whether each column reference holds one value, printed the same,
    /// in every row it is read for, by its location in [`Self::sql`].
    column_ref_single_value: HashMap<i32, bool>,
    /// The data-modifying statements, in the order they were analyzed.
    writes: Vec<crate::condition::WriteStatement>,
    /// The relations whose rows the query reads or writes, with the command.
    relation_uses: Vec<(PgClassOid, char)>,
    /// The views the query deletes from, each with the table the rows are
    /// deleted from (see [`QueryView::delete_base`]).
    delete_bases: Vec<(PgClassOid, PgClassOid)>,
    /// What each table reference resolved to, by its location in
    /// [`Self::sql`].
    relations_at: HashMap<i32, RelationAt>,
}

impl QueryView {
    /// Whether the `IS [NOT] NULL` test at `location` (a byte offset in
    /// [`Self::sql`]: the `NullTest`'s location), a top-level `AND`
    /// argument of a `WHERE`, `JOIN … ON` or `HAVING`, tests a value the
    /// other arguments (not `IS [NOT] NULL` tests themselves) being TRUE
    /// prove non-NULL: a row where it is NULL is dropped by them. `None`
    /// when the test is not such an argument.
    pub fn null_test_settled(&self, location: i32) -> Option<bool> {
        self.null_test_settled.get(&location).copied()
    }

    /// Whether the column reference at `location` (a byte offset in
    /// [`Self::sql`]: the `ColumnRef`'s location) holds the same value in
    /// every row it is read for — in the select list, every row its level
    /// returns — and equal values of its type print the same: it is
    /// non-NULL there and the analysis knows it is one value for the
    /// execution (equal to a constant or a parameter in the `WHERE`, an
    /// `IN` of one value, a CHECK constraint fixing it, a column equal to
    /// one of those), and its type's equality is identity on its output
    /// (`numeric` `1.0 = 1.00`, `float8` `-0 = 0`, `interval`, `bpchar`,
    /// a nondeterministic collation are not). `None` when the reference
    /// was not analyzed as a column.
    pub fn column_ref_single_value(&self, location: i32) -> Option<bool> {
        self.column_ref_single_value.get(&location).copied()
    }

    /// The query's data-modifying statements — its INSERTs (`ON CONFLICT DO
    /// UPDATE SET` included), UPDATEs and MERGEs, data-modifying CTEs too —
    /// each with the relation it writes as the analyzer resolved it (a CTE
    /// of the same name or the search path can't mislead it) and the values
    /// it writes into the relation's columns: one entry per VALUES row and
    /// assignment.
    pub fn writes(&self) -> &[crate::condition::WriteStatement] {
        &self.writes
    }

    /// The relations whose rows the query reads in FROM (`r`) or writes as
    /// a statement's target (`a` INSERT, `w` UPDATE, `d` DELETE; a MERGE
    /// each command it has an action of), as the analyzer resolved them.
    pub fn relation_uses(&self) -> &[(PgClassOid, char)] {
        &self.relation_uses
    }

    /// When the query deletes rows of view `relid` (a DELETE, a MERGE's
    /// DELETE action: a `d` of [`Self::relation_uses`]) and the view is
    /// automatically updatable down to a table for it — through a chain of
    /// views, with no DO INSTEAD rule or INSTEAD OF trigger for the command
    /// on the way, as PostgreSQL's rewriter follows it: that table, whose
    /// rows are the ones deleted. `None` for a table, or a view whose
    /// deletes are something else.
    pub fn delete_base(&self, relid: PgClassOid) -> Option<PgClassOid> {
        self.delete_bases
            .iter()
            .find(|(view, _)| *view == relid)
            .map(|&(_, base)| base)
    }

    /// What the table reference `rv` — a `RangeVar` of [`Self::tree`] in a
    /// FROM clause, a JOIN, a sublink or a CTE body, or the target of an
    /// INSERT, UPDATE, DELETE or MERGE — resolved to, as the analyzer
    /// resolved it: a `WITH` query of the same name, or the relation the
    /// search path the query was analyzed with (a role's, for
    /// [`PgCatalog::query_view_as`]) finds. `None` when the analyzer
    /// resolved no such reference there (a trigger's transition table, a
    /// reference of a statement it doesn't analyze), or resolved it two
    /// different ways.
    pub fn relation_of(&self, rv: &typedpg_pg_query::ast::RangeVar) -> Option<RelationRef> {
        let fact = self.relations_at.get(&rv.location)?;
        (fact.name.0 == rv.catalogname && fact.name.1 == rv.schemaname && fact.name.2 == rv.relname)
            .then_some(fact.target)
            .flatten()
    }

    /// Whether a row may take the branch of the `CASE` `WHEN` at
    /// `location` (a byte offset in [`Self::sql`]: the `CaseWhen`'s
    /// location): with what holds there — the `WHEN`s before it not TRUE,
    /// the conditions around the `CASE`, the CHECK constraints — the
    /// `WHEN` can be TRUE (for a simple `CASE x WHEN v`, `x = v`). `None`
    /// when no such `WHEN` was inferred there.
    pub fn case_when_reached(&self, location: i32) -> Option<bool> {
        self.case_when_reached.get(&location).copied()
    }

    /// Whether a row may get past the `CASE` `WHEN` at `location`
    /// (see [`Self::case_when_reached`]): it and every `WHEN` before it can
    /// all be not TRUE. `false`: the branches after it are never taken.
    pub fn case_when_passed(&self, location: i32) -> Option<bool> {
        self.case_when_passed.get(&location).copied()
    }

    /// What the analyzer proved of the comparison or `IN` list at
    /// `location` (a byte offset in [`Self::sql`]: the `A_Expr`'s own
    /// location) where it is evaluated — always TRUE, or never TRUE — and
    /// why (see [`crate::ConditionFact`]). `None` when nothing was proved
    /// there, or two inferences of it disagree.
    pub fn condition_fact(&self, location: i32) -> Option<&crate::condition::ConditionFact> {
        self.condition_facts.get(&location)
    }

    /// The outer joins of its query level the `WHERE` conjunct at
    /// `location` (a byte offset in [`Self::sql`]: the conjunct node's own
    /// location) makes inner ones: it is never TRUE for a row whose entry
    /// on the join's nullable side is null-extended. Joins already never
    /// null-extending that side (a foreign key's parent, `ON true` to a
    /// row always there) are not listed. `None` when there is none.
    pub fn nullified_joins(&self, location: i32) -> Option<&[NullifiedJoin]> {
        self.nullified_joins.get(&location).map(Vec::as_slice)
    }

    /// What the analyzer proved about the `= ANY` / `IN` or `<> ALL` sublink at
    /// `location` (a byte offset in [`Self::sql`]): whether some left-hand
    /// expression and whether some subquery output column may be NULL.
    /// `None` when no such sublink was inferred there.
    pub fn sublink_nullability(&self, location: i32) -> Option<SublinkNullability> {
        self.sublink_nullability.get(&location).copied()
    }

    /// Whether the argument of the `IS [NOT] NULL` test at `location` (a
    /// byte offset in [`Self::sql`]) may be NULL. `None` when no such test
    /// was inferred there, or when its argument is a row / composite value
    /// (whose `IS NULL` semantics differ).
    pub fn null_test_arg_nullable(&self, location: i32) -> Option<bool> {
        self.null_test_arg_nullable.get(&location).copied()
    }

    /// The facts of the `COALESCE` call at `location` (a byte offset in
    /// [`Self::sql`]), or `None` when none was inferred there.
    pub fn coalesce_fact(&self, location: i32) -> Option<CoalesceFact> {
        self.coalesce_facts.get(&location).cloned()
    }

    /// Whether the explicit cast at `location` (a byte offset in
    /// [`Self::sql`]: a `TypeCast`'s own location) changes nothing — its
    /// operand, neither an untyped literal nor a parameter, already has the
    /// target type and type modifier. `None` when no cast was inferred
    /// there.
    pub fn cast_is_redundant(&self, location: i32) -> Option<bool> {
        self.redundant_casts.get(&location).copied()
    }

    /// Whether the `CASE` at `location` (a byte offset in [`Self::sql`]),
    /// which has no ELSE, may result in its implicit NULL: no WHEN
    /// certainly folds to TRUE and the analyzer doesn't prove the WHENs
    /// cover every row (`CASE WHEN active THEN … WHEN NOT active THEN …`
    /// over a NOT NULL column does). `None` when no such `CASE` was
    /// inferred there.
    pub fn case_else_reachable(&self, location: i32) -> Option<bool> {
        self.case_else_reachable.get(&location).copied()
    }

    /// What the column reference at `location` (a byte offset in
    /// [`Self::sql`]: a `ColumnRef`'s own location) resolved to: a column
    /// or the whole row of a FROM entry. `None` when no reference was
    /// resolved there (an output-column name in `ORDER BY`, a system
    /// column, a SQL function parameter).
    pub fn column_ref_binding(&self, location: i32) -> Option<&ColumnRefBinding> {
        self.column_ref_bindings.get(&location)
    }

    /// How the value of `node` — a node of [`Self::tree`] — is converted to
    /// the type its context takes: an operator's or function's declared
    /// argument type, the common type of a `CASE`, `COALESCE`, `GREATEST` /
    /// `LEAST` or a `UNION` column, an `INSERT` / `UPDATE` column's type, or
    /// a written cast. `None` when it is not converted (an untyped literal
    /// or parameter typed by its context included, and a value a
    /// polymorphic parameter takes as it is: an enum's `anyenum` `=`; an
    /// `anycompatible` one, whose common type may convert it, records no
    /// conversion either), when the analyzer saw
    /// no such site, or when it inferred the site two ways.
    pub fn value_conversion(
        &self,
        node: typedpg_pg_query::NodeRef<'_>,
    ) -> Option<crate::ValueConversion> {
        self.type_facts.conversion(node)
    }

    /// The operand and result types of the operator call (`A_Expr`) at
    /// `location` (a byte offset in [`Self::sql`]: the operator's own
    /// location). `None` when no operator was resolved there, or when the
    /// site was inferred with different types.
    pub fn operator_types(&self, location: i32) -> Option<crate::OperatorTypes> {
        self.type_facts.operator(location)
    }

    /// Whether every operator the operator call at `location` (a byte
    /// offset in [`Self::sql`]: an `A_Expr`'s own location, or a simple
    /// `CASE`'s `WHEN` for its `test = value`) resolved to is strict on its
    /// operands as written: its function is `STRICT` and so is each
    /// implicit coercion of an operand to the operator's declared argument
    /// type, so a NULL operand makes the result NULL. `None` when no
    /// operator was resolved there.
    pub fn operator_is_strict(&self, location: i32) -> Option<bool> {
        self.type_facts.operator_strict(location)
    }

    /// Whether every operator the operator call at `location` (as for
    /// [`Self::operator_is_strict`]) resolved to runs only functions that
    /// give one value for given arguments within the statement: its
    /// function and the implicit coercions of its operands are neither
    /// VOLATILE nor set-returning. `None` when no operator was resolved
    /// there.
    pub fn operator_is_nonvolatile(&self, location: i32) -> Option<bool> {
        self.type_facts.operator_nonvolatile(location)
    }

    /// Whether the `WHEN` condition of a searched `CASE`, at `location` (a
    /// byte offset in [`Self::sql`]: the `CaseWhen`'s location), is of type
    /// `boolean` (not a domain over it) and never NULL: it holds no
    /// parameter, and the analyzer proves it NOT NULL. `None` when no such
    /// condition was inferred there.
    pub fn case_condition_not_null(&self, location: i32) -> Option<bool> {
        self.case_condition_not_null.get(&location).copied()
    }

    /// Whether the argument of the `count(x)` call at `location` (a byte
    /// offset in [`Self::sql`]: the `FuncCall`'s location) may be NULL: a
    /// call the analyzer resolved to `pg_catalog.count("any")`, without `*`
    /// or `DISTINCT`, over a value that is not a row / composite one. A
    /// parameter anywhere in the argument makes it nullable (the caller may
    /// pass NULL). `None` when no such call was inferred there.
    pub fn count_arg_nullable(&self, location: i32) -> Option<bool> {
        self.count_arg_nullable.get(&location).copied()
    }

    /// The byte offset in the original query text of `offset_in_sql`, a
    /// byte offset in [`Self::sql`].
    pub fn original_offset(&self, offset_in_sql: usize) -> usize {
        self.lex.original_offset(offset_in_sql)
    }

    /// [`Self::original_offset`] for a byte range.
    pub fn original_span(&self, span: std::ops::Range<usize>) -> std::ops::Range<usize> {
        let (start, end) = self.lex.original_span(span.start, span.end);
        start..end
    }
}

/// An [`AnalyzeError`] and where in the analyzed text it is.
#[derive(Debug)]
pub struct LocatedError {
    pub error: AnalyzeError,
    /// The byte offset in the analyzed text the diagnostic points at.
    pub offset: Option<usize>,
}

impl LocatedError {
    fn new(error: AnalyzeError) -> Self {
        let offset = crate::diagnostic::primary_offset_of(&error.to_string());
        LocatedError { error, offset }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Event {
        kind: &'static str,
        span: std::ops::Range<usize>,
        table_existed: bool,
    }

    struct Recorder {
        events: Vec<Event>,
    }

    impl MigrationObserver for Recorder {
        fn before(&mut self, catalog: &PgCatalog, statement: &MigrationStatement<'_>) {
            let kind = match statement.node {
                typedpg_pg_query::ast::Node::CreateStmt(_) => "create",
                typedpg_pg_query::ast::Node::AlterTableStmt(_) => "alter",
                _ => "other",
            };
            self.events.push(Event {
                kind,
                span: statement.span.clone(),
                table_existed: catalog.resolve_table(None, "t").is_some(),
            });
        }
    }

    #[test]
    fn observed_migration_sees_every_statement_in_order_with_its_span() {
        let sql =
            "-- a leading comment\nCREATE TABLE t (id int);\n\nALTER TABLE t ADD COLUMN x int;";
        let mut catalog = PgCatalog::new().unwrap();
        let mut recorder = Recorder { events: Vec::new() };
        catalog
            .apply_migration_observed("001_t.sql", sql, &mut recorder)
            .unwrap();
        assert_eq!(recorder.events.len(), 2);
        assert_eq!(recorder.events[0].kind, "create");
        assert_eq!(recorder.events[1].kind, "alter");
        assert!(!recorder.events[0].table_existed);
        // `before` of the second statement sees what the first one created.
        assert!(recorder.events[1].table_existed);
        // Spans are the `RawStmt` ranges: the statement's text, without the
        // comments and whitespace that lead into it.
        for event in &recorder.events {
            assert!(event.span.start < event.span.end);
            assert!(event.span.end <= sql.len());
        }
        assert_eq!(
            &sql[recorder.events[0].span.clone()],
            "CREATE TABLE t (id int)"
        );
        assert_eq!(
            &sql[recorder.events[1].span.clone()],
            "ALTER TABLE t ADD COLUMN x int"
        );
    }

    #[test]
    fn user_object_counts_are_what_the_migrations_created() {
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_sql(
                "CREATE TABLE things (id integer PRIMARY KEY, name text);
                 CREATE VIEW thing_names AS SELECT name FROM things;
                 CREATE INDEX things_name_idx ON things (name);
                 CREATE SEQUENCE things_seq;
                 CREATE TYPE mood AS ENUM ('ok', 'bad');
                 CREATE DOMAIN email AS text;
                 CREATE FUNCTION thing_count() RETURNS bigint
                     LANGUAGE sql AS 'SELECT count(*) FROM things';
                 CREATE EXTENSION citext;",
            )
            .unwrap();
        let counts = catalog.user_object_counts();
        // The seed's objects and the extensions' are not the migrations'.
        assert_eq!(
            counts,
            UserObjectCounts {
                tables: 1,
                views: 1,
                // The primary key's index and `things_name_idx`.
                indexes: 2,
                sequences: 1,
                // The enum and the domain: not the arrays, nor the relation
                // row types.
                types: 2,
                functions: 1,
                extensions: 1,
            }
        );
        // The seed alone has no user objects.
        assert_eq!(
            PgCatalog::new().unwrap().user_object_counts(),
            UserObjectCounts::default()
        );
    }
}
