//! SQL lint rules for typedpg queries.
//!
//! [`lint_query`] analyzes a query through [`PgCatalog::query_view`] — the
//! text and parse tree as written, before the query simplifications — and
//! runs every enabled [`Rule`] over it. Findings carry the configured
//! severity, a message and an optional help line; a query finding is placed
//! at a byte range in the original query text, a call-site finding at the
//! method identifier the caller saw (see [`lint_query_called`]). Every rule
//! but the two meta rules belongs to a [`Category`], whose level is the
//! rule's default level and which the configuration can set as a whole; a
//! finding's [`Finding::label`] shows it (`error[correctness/null_comparison]`).
//!
//! A comment `-- typedpg-lint: allow(rule_a, rule_b)` (or the `/* … */`
//! form) in the query suppresses those rules for the whole query. An
//! unknown rule name in one is an error finding that cannot be configured.
//!
//! [`lint_migrations`] applies a database's migration files and runs the
//! migration rules on tables that already had rows when each file started,
//! then the schema rules over the final catalog. Its findings are placed in
//! the file text; the TypeScript CLI prints them beside the query findings.
//!
//! [`report`] builds and renders the one report both CLIs print: the
//! `typedpg check` boxes in the human format, as one JSON object, or as
//! SARIF.

mod call_site;
mod deployed;
#[cfg(feature = "pg_sanity")]
mod deployed_oracle;
mod ignore;
mod json_stringify;
#[cfg(feature = "pg_sanity")]
mod migration_oracle;
mod migrations;
/// The map the CLIs run their independent analyses with, across the
/// machine's cores: not part of the lint's API.
#[doc(hidden)]
pub mod parallel;
pub mod report;
mod rules;

/// The lint oracle's hooks for its corpus run (`tests/lint_oracle.rs`).
#[cfg(feature = "pg_sanity")]
#[doc(hidden)]
pub mod oracle {
    pub use crate::deployed_oracle::{
        Case as DeployedCase, Report as DeployedReport, run as run_deployed,
    };
    pub use crate::rules::oracle::{collect, take_stats};
}

pub use deployed::{
    Decoding, DeployedKind, DeployedQuery, Deployment, LabelArm, NewSchema, RustLabels,
    deployed_query_breakage,
};
pub use ignore::IgnoreSet;
pub use json_stringify::lint_copy_in_called;
pub use migrations::{
    LintedMigrations, MigrationFile, MigrationFinding, MigrationLint, lint_migrations,
};

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::path::Path;

use typedpg_analyzer::{LocatedError, PgCatalog};
use typedpg_core::config::LintConfig;
use typedpg_pg_query::ast::Token;

/// How severe a finding is, ordered from least to most severe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    /// The severity's configuration key and rendered name.
    pub fn name(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Error => "error",
        }
    }

    /// The severity named `name` (see [`Severity::name`]).
    pub fn from_name(name: &str) -> Option<Severity> {
        [Severity::Info, Severity::Warning, Severity::Error]
            .into_iter()
            .find(|s| s.name() == name)
    }
}

impl std::fmt::Display for Severity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// What kind of problem a rule reports. Every rule but the two meta rules
/// belongs to exactly one category, and the category's level is the rule's
/// default level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Category {
    /// The query or migration is wrong: it fails, or returns the wrong rows.
    Correctness,
    /// A privilege, a row-level security policy or a search path lets
    /// someone do, or see, what they shouldn't.
    Security,
    /// The statement probably doesn't do what its author meant.
    Suspicious,
    /// A migration statement blocks, locks or scans the table it changes.
    Locking,
    /// The statement is slower than it needs to be.
    Performance,
    /// The statement repeats, or leaves in place, something the schema or
    /// the query already settles.
    Redundant,
    /// The statement works, but is harder to read than it needs to be.
    Style,
    /// A matter of taste: off by default, enabled with a level.
    Pedantic,
}

impl Category {
    /// Every category, in the order the docs list them.
    pub const ALL: [Category; 8] = [
        Category::Correctness,
        Category::Security,
        Category::Suspicious,
        Category::Locking,
        Category::Performance,
        Category::Redundant,
        Category::Style,
        Category::Pedantic,
    ];

    /// The category's configuration key and rendered name.
    pub fn name(self) -> &'static str {
        match self {
            Category::Correctness => "correctness",
            Category::Security => "security",
            Category::Suspicious => "suspicious",
            Category::Locking => "locking",
            Category::Performance => "performance",
            Category::Redundant => "redundant",
            Category::Style => "style",
            Category::Pedantic => "pedantic",
        }
    }

    /// The category named `name` (see [`Category::name`]).
    pub fn from_name(name: &str) -> Option<Category> {
        Category::ALL
            .into_iter()
            .find(|category| category.name() == name)
    }

    /// The severity the category's rules report unless the configuration
    /// overrides it, or `None` when the category is off by default.
    pub fn default_level(self) -> Option<Severity> {
        match self {
            Category::Correctness | Category::Security => Some(Severity::Error),
            Category::Suspicious | Category::Locking | Category::Performance => {
                Some(Severity::Warning)
            }
            Category::Redundant | Category::Style => Some(Severity::Info),
            Category::Pedantic => None,
        }
    }
}

impl std::fmt::Display for Category {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// A lint rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rule {
    /// A comparison with a `NULL` literal, which is never true.
    NullComparison,
    /// An `UPDATE` or `DELETE` with no `WHERE` clause.
    UnboundedWrite,
    /// A `NOT IN (SELECT …)` whose left side or subquery output may be NULL.
    NotInNullable,
    /// A `CREATE INDEX` without `CONCURRENTLY` on an existing table.
    CreateIndexBlocking,
    /// An `ADD CONSTRAINT` / `ADD COLUMN` that validates existing rows.
    AddConstraintScan,
    /// An `ALTER COLUMN … SET NOT NULL` that scans the table.
    SetNotNullScan,
    /// An `ALTER TABLE` that rewrites the whole table under a lock.
    AlterTableRewrite,
    /// A foreign key whose referencing columns have no index.
    FkWithoutIndex,
    /// An index another index on the table already covers.
    RedundantIndex,
    /// A `sql!` binding whose parameter would capture the same variable
    /// without it (`x = x`, or a bare `x`).
    RedundantBinding,
    /// A `sql!` binding that only renames a variable (`p = v`).
    RenamingBinding,
    /// `IS [NOT] NULL` or `COALESCE` on a value that is never NULL.
    RedundantNullCheck,
    /// `LIMIT`, `OFFSET` or `DISTINCT ON` without `ORDER BY`.
    LimitWithoutOrder,
    /// A `LIMIT` on a query that returns at most one row.
    RedundantLimit,
    /// A `DISTINCT` on rows that are already distinct.
    RedundantDistinct,
    /// A `WHERE`, `JOIN … ON` or `HAVING` condition (or an `AND` argument of
    /// one) that is always true or never true.
    ConstantCondition,
    /// A `CASE` branch that is never taken.
    UnreachableCaseBranch,
    /// A `CASE` without `ELSE` whose `WHEN`s may all fail: it is NULL then.
    CaseWithoutElse,
    /// A cast to the type its operand already has.
    RedundantCast,
    /// An output column alias naming the column what it already is.
    RedundantAlias,
    /// An unqualified column reference in a subquery that resolves to an
    /// outer query's relation.
    OuterReferenceInSubquery,
    /// FROM items joined with no condition connecting them.
    CartesianJoin,
    /// An `INSERT` without a column list.
    InsertWithoutColumns,
    /// An `UPDATE` assigning a column its own value.
    SelfAssignment,
    /// A `WITH` query nothing references.
    UnusedCte,
    /// A `CASE` that is a `COALESCE` or its own condition.
    SimplifiableCase,
    /// A `LIKE` pattern built from a parameter whose `%` and `_` are not
    /// escaped.
    LikeUnescapedParam,
    /// A join that can't change the rows and whose table nothing reads.
    RedundantJoin,
    /// A scalar subquery used as a value that may return more than one row.
    ScalarSubqueryMultipleRows,
    /// An implicit conversion between `timestamp` (or `date`) and
    /// `timestamptz`, whose result depends on the session's `TimeZone`.
    TimestampTimezoneMix,
    /// An integer division whose truncated result is then used as a
    /// non-integer value.
    IntegerDivision,
    /// An outer join whose nullable side the `WHERE` clause rejects when
    /// null-extended: it behaves as an inner join.
    LeftJoinNullified,
    /// An `INSERT` or `UPDATE` storing a constant a `CHECK` constraint
    /// rejects: it fails for every row it writes.
    CheckViolation,
    /// An `ORDER BY` whose keys can tie under `LIMIT` / `OFFSET` / `DISTINCT
    /// ON`: which of the tied rows come back is arbitrary.
    UnstableOrder,
    /// `ORDER BY` keys that can't change the order: after keys that already
    /// determine a unique row, pinned to a constant by `WHERE`, repeated, or
    /// in a query or subquery whose order nothing observes.
    RedundantOrderBy,
    /// `GROUP BY` keys determined by the other keys (a unique key of their
    /// table) or pinned to a constant by `WHERE`.
    RedundantGroupBy,
    /// `count(expr)` over a value that is never NULL: it is `count(*)`.
    RedundantCountArgument,
    /// A comparison that wraps an indexed column in a cast, function or
    /// arithmetic (or converts it implicitly), so its index can't serve it.
    NonSargablePredicate,
    /// An `=` / `<>` / `IN` comparison of floating-point values.
    FloatEquality,
    /// A foreign key whose column types differ from the referenced columns.
    FkTypeMismatch,
    /// A migration taking a blocking lock without `SET lock_timeout`.
    LockWithoutTimeout,
    /// A `DROP INDEX` without `CONCURRENTLY` on an existing table.
    DropIndexBlocking,
    /// A `REINDEX` without `CONCURRENTLY`, `VACUUM FULL`, `CLUSTER` or
    /// `REPACK` without `CONCURRENTLY` on an existing table.
    RebuildBlocking,
    /// A `DETACH PARTITION` without `CONCURRENTLY` on an existing table.
    DetachPartitionBlocking,
    /// A `VALIDATE CONSTRAINT` in the transaction that added the constraint
    /// `NOT VALID`.
    ValidateConstraintBlocking,
    /// An `ATTACH PARTITION` that scans the partition to check its bound.
    AttachPartitionScan,
    /// A constraint left `NOT VALID` at the end of the migrations, which
    /// typedpg does not rely on until it is validated.
    UnvalidatedConstraint,
    /// A table without a primary key.
    TableWithoutPrimaryKey,
    /// Row-level security policies on a table that does not enable it.
    PolicyWithoutRls,
    /// Row-level security enabled on a table with no policy.
    RlsWithoutPolicy,
    /// A `SECURITY DEFINER` routine without `SET search_path`.
    SecurityDefinerWithoutSearchPath,
    /// A `timestamp without time zone` column.
    PreferTimestamptz,
    /// A `serial` column instead of an identity column.
    PreferIdentity,
    /// A `varchar(n)` or `char(n)` column instead of `text`.
    PreferText,
    /// An `int2` or `int4` primary key.
    PreferBigintPk,
    /// A `json` column instead of `jsonb`.
    PreferJsonb,
    /// `fetch_one` / `fetch_optional` on a query not proven to return at most
    /// one row.
    FetchOneMultipleRows,
    /// `fetch_all` on a query that returns at most one row.
    FetchAllSingleRow,
    /// `execute()` on a statement whose `RETURNING` rows are discarded.
    UnusedReturning,
    /// A migration that breaks a query of the code deployed at
    /// `--previous-deployment`, which keeps running while it is applied.
    DeployedQueryBreakage,
    /// A `JSON.stringify(…)` passed as the value of a `json` / `jsonb`
    /// parameter, which the TypeScript runtime encodes again: a JSON string
    /// is stored instead of the value. TypeScript only.
    JsonStringifyParam,
    /// A `FROM` list that joins relations with commas instead of `JOIN …
    /// ON`.
    CommaJoin,
    /// `ORDER BY`, `GROUP BY` or `DISTINCT ON` by an output column's
    /// position.
    OrdinalReference,
    /// A comparison of a boolean value with the literal `true` or `false`.
    BooleanComparison,
    /// A malformed or unknown rule name in an allow comment. Never
    /// configurable and never suppressible: it is always an error.
    InvalidAllow,
    /// A rule offered a fix that would change the query: a typedpg bug. The
    /// fix is withheld and this warning asks for a report. Never
    /// configurable and never suppressible.
    InternalError,
}

impl Rule {
    /// Every configurable rule.
    pub const ALL: [Rule; 64] = [
        Rule::NullComparison,
        Rule::UnboundedWrite,
        Rule::NotInNullable,
        Rule::CreateIndexBlocking,
        Rule::AddConstraintScan,
        Rule::SetNotNullScan,
        Rule::AlterTableRewrite,
        Rule::FkWithoutIndex,
        Rule::RedundantIndex,
        Rule::RedundantBinding,
        Rule::RenamingBinding,
        Rule::RedundantNullCheck,
        Rule::LimitWithoutOrder,
        Rule::RedundantLimit,
        Rule::RedundantDistinct,
        Rule::ConstantCondition,
        Rule::UnreachableCaseBranch,
        Rule::CaseWithoutElse,
        Rule::RedundantCast,
        Rule::RedundantAlias,
        Rule::OuterReferenceInSubquery,
        Rule::CartesianJoin,
        Rule::InsertWithoutColumns,
        Rule::SelfAssignment,
        Rule::UnusedCte,
        Rule::SimplifiableCase,
        Rule::LikeUnescapedParam,
        Rule::RedundantJoin,
        Rule::ScalarSubqueryMultipleRows,
        Rule::TimestampTimezoneMix,
        Rule::IntegerDivision,
        Rule::LeftJoinNullified,
        Rule::CheckViolation,
        Rule::UnstableOrder,
        Rule::RedundantOrderBy,
        Rule::RedundantGroupBy,
        Rule::RedundantCountArgument,
        Rule::NonSargablePredicate,
        Rule::FloatEquality,
        Rule::FkTypeMismatch,
        Rule::LockWithoutTimeout,
        Rule::DropIndexBlocking,
        Rule::RebuildBlocking,
        Rule::DetachPartitionBlocking,
        Rule::ValidateConstraintBlocking,
        Rule::AttachPartitionScan,
        Rule::UnvalidatedConstraint,
        Rule::TableWithoutPrimaryKey,
        Rule::PolicyWithoutRls,
        Rule::RlsWithoutPolicy,
        Rule::SecurityDefinerWithoutSearchPath,
        Rule::PreferTimestamptz,
        Rule::PreferIdentity,
        Rule::PreferText,
        Rule::PreferBigintPk,
        Rule::PreferJsonb,
        Rule::FetchOneMultipleRows,
        Rule::FetchAllSingleRow,
        Rule::UnusedReturning,
        Rule::DeployedQueryBreakage,
        Rule::JsonStringifyParam,
        Rule::CommaJoin,
        Rule::OrdinalReference,
        Rule::BooleanComparison,
    ];

    /// The rule's configuration key (`[package.metadata.typedpg.lint]`, and
    /// the TypeScript CLI's `lint` object in camelCase).
    pub fn name(self) -> &'static str {
        match self {
            Rule::NullComparison => "null_comparison",
            Rule::UnboundedWrite => "unbounded_write",
            Rule::NotInNullable => "not_in_nullable",
            Rule::CreateIndexBlocking => "create_index_blocking",
            Rule::AddConstraintScan => "add_constraint_scan",
            Rule::SetNotNullScan => "set_not_null_scan",
            Rule::AlterTableRewrite => "alter_table_rewrite",
            Rule::FkWithoutIndex => "fk_without_index",
            Rule::RedundantIndex => "redundant_index",
            Rule::RedundantBinding => "redundant_binding",
            Rule::RenamingBinding => "renaming_binding",
            Rule::RedundantNullCheck => "redundant_null_check",
            Rule::LimitWithoutOrder => "limit_without_order",
            Rule::RedundantLimit => "redundant_limit",
            Rule::RedundantDistinct => "redundant_distinct",
            Rule::ConstantCondition => "constant_condition",
            Rule::UnreachableCaseBranch => "unreachable_case_branch",
            Rule::CaseWithoutElse => "case_without_else",
            Rule::RedundantCast => "redundant_cast",
            Rule::RedundantAlias => "redundant_alias",
            Rule::OuterReferenceInSubquery => "outer_reference_in_subquery",
            Rule::CartesianJoin => "cartesian_join",
            Rule::InsertWithoutColumns => "insert_without_columns",
            Rule::SelfAssignment => "self_assignment",
            Rule::UnusedCte => "unused_cte",
            Rule::SimplifiableCase => "simplifiable_case",
            Rule::LikeUnescapedParam => "like_unescaped_param",
            Rule::RedundantJoin => "redundant_join",
            Rule::ScalarSubqueryMultipleRows => "scalar_subquery_multiple_rows",
            Rule::TimestampTimezoneMix => "timestamp_timezone_mix",
            Rule::IntegerDivision => "integer_division",
            Rule::LeftJoinNullified => "left_join_nullified",
            Rule::CheckViolation => "check_violation",
            Rule::UnstableOrder => "unstable_order",
            Rule::RedundantOrderBy => "redundant_order_by",
            Rule::RedundantGroupBy => "redundant_group_by",
            Rule::RedundantCountArgument => "redundant_count_argument",
            Rule::NonSargablePredicate => "non_sargable_predicate",
            Rule::FloatEquality => "float_equality",
            Rule::FkTypeMismatch => "fk_type_mismatch",
            Rule::LockWithoutTimeout => "lock_without_timeout",
            Rule::DropIndexBlocking => "drop_index_blocking",
            Rule::RebuildBlocking => "rebuild_blocking",
            Rule::DetachPartitionBlocking => "detach_partition_blocking",
            Rule::ValidateConstraintBlocking => "validate_constraint_blocking",
            Rule::AttachPartitionScan => "attach_partition_scan",
            Rule::UnvalidatedConstraint => "unvalidated_constraint",
            Rule::TableWithoutPrimaryKey => "table_without_primary_key",
            Rule::PolicyWithoutRls => "policy_without_rls",
            Rule::RlsWithoutPolicy => "rls_without_policy",
            Rule::SecurityDefinerWithoutSearchPath => "security_definer_without_search_path",
            Rule::PreferTimestamptz => "prefer_timestamptz",
            Rule::PreferIdentity => "prefer_identity",
            Rule::PreferText => "prefer_text",
            Rule::PreferBigintPk => "prefer_bigint_pk",
            Rule::PreferJsonb => "prefer_jsonb",
            Rule::FetchOneMultipleRows => "fetch_one_multiple_rows",
            Rule::FetchAllSingleRow => "fetch_all_single_row",
            Rule::UnusedReturning => "unused_returning",
            Rule::DeployedQueryBreakage => "deployed_query_breakage",
            Rule::JsonStringifyParam => "json_stringify_param",
            Rule::CommaJoin => "comma_join",
            Rule::OrdinalReference => "ordinal_reference",
            Rule::BooleanComparison => "boolean_comparison",
            Rule::InvalidAllow => "invalid_allow",
            Rule::InternalError => "internal_error",
        }
    }

    /// The configurable rule named `name` (see [`Rule::name`]).
    pub fn from_name(name: &str) -> Option<Rule> {
        Rule::ALL.into_iter().find(|r| r.name() == name)
    }

    /// A one-line description of what the rule reports, used by the SARIF
    /// rule metadata.
    /// The page documenting the rule: `docs/lint/<name>.md` in the
    /// repository.
    pub fn docs_url(self) -> String {
        format!(
            "https://github.com/cubos/typedpg/blob/main/docs/lint/{}.md",
            self.name()
        )
    }

    pub fn description(self) -> &'static str {
        match self {
            Rule::NullComparison => "comparison with NULL is never true",
            Rule::UnboundedWrite => "UPDATE or DELETE without a WHERE clause",
            Rule::NotInNullable => {
                "NOT IN (SELECT …) that returns no rows because a side may be NULL"
            }
            Rule::CreateIndexBlocking => {
                "CREATE INDEX without CONCURRENTLY on a table that already has rows"
            }
            Rule::AddConstraintScan => "a constraint that validates existing rows under a lock",
            Rule::SetNotNullScan => "SET NOT NULL that scans every row of the table",
            Rule::AlterTableRewrite => "ALTER TABLE that rewrites every row under a lock",
            Rule::FkWithoutIndex => "a foreign key whose referencing columns have no index",
            Rule::RedundantIndex => "an index another index on the table already covers",
            Rule::RedundantBinding => "a `sql!` binding the parameter would capture without it",
            Rule::RenamingBinding => "a `sql!` binding that only renames a variable",
            Rule::RedundantNullCheck => "IS [NOT] NULL or COALESCE on a value that is never NULL",
            Rule::LimitWithoutOrder => {
                "LIMIT, OFFSET or DISTINCT ON without ORDER BY picks arbitrary rows"
            }
            Rule::RedundantLimit => "a LIMIT on a query that returns at most one row",
            Rule::RedundantDistinct => "a DISTINCT on rows that are already distinct",
            Rule::ConstantCondition => "a condition that is always true or never true",
            Rule::UnreachableCaseBranch => "a CASE branch that is never taken",
            Rule::CaseWithoutElse => {
                "a CASE without ELSE whose WHENs may all be false, which makes it NULL"
            }
            Rule::RedundantCast => "a cast to the type its operand already has",
            Rule::RedundantAlias => {
                "an output column alias that names the column what it already is"
            }
            Rule::OuterReferenceInSubquery => {
                "an unqualified column reference in a subquery that resolves to an outer query"
            }
            Rule::CartesianJoin => "FROM items joined with no condition connecting them",
            Rule::InsertWithoutColumns => "an INSERT without a column list",
            Rule::SelfAssignment => "an UPDATE that assigns a column its own value",
            Rule::UnusedCte => "a WITH query nothing references",
            Rule::SimplifiableCase => "a CASE that is a COALESCE or its own condition",
            Rule::LikeUnescapedParam => {
                "a LIKE pattern built from a parameter whose % and _ are not escaped"
            }
            Rule::RedundantJoin => {
                "a join that can't change the rows and whose table nothing else reads"
            }
            Rule::ScalarSubqueryMultipleRows => {
                "a scalar subquery used as a value that may return more than one row"
            }
            Rule::TimestampTimezoneMix => {
                "an implicit timestamp/timestamptz conversion that depends on the session's TimeZone"
            }
            Rule::IntegerDivision => {
                "an integer division whose truncated result is used as a non-integer value"
            }
            Rule::LeftJoinNullified => {
                "an outer join the WHERE clause turns into an inner join by rejecting its \
                 null-extended rows"
            }
            Rule::CheckViolation => {
                "an INSERT or UPDATE storing a constant a CHECK constraint rejects"
            }
            Rule::UnstableOrder => {
                "an ORDER BY with LIMIT, OFFSET or DISTINCT ON whose keys can tie"
            }
            Rule::RedundantOrderBy => "ORDER BY keys that can't change the order of the rows",
            Rule::RedundantGroupBy => {
                "GROUP BY keys determined by the other keys or pinned to a constant"
            }
            Rule::RedundantCountArgument => {
                "count(expr) over a value that is never NULL, which is count(*)"
            }
            Rule::NonSargablePredicate => {
                "a comparison wrapping an indexed column so its index can't serve it"
            }
            Rule::FloatEquality => "an equality comparison of floating-point values",
            Rule::FkTypeMismatch => {
                "a foreign key whose column types differ from the referenced columns"
            }
            Rule::LockWithoutTimeout => {
                "a migration taking a blocking lock on an existing table without SET lock_timeout"
            }
            Rule::DropIndexBlocking => {
                "DROP INDEX without CONCURRENTLY on a table that already has rows"
            }
            Rule::RebuildBlocking => {
                "REINDEX, VACUUM FULL, CLUSTER or REPACK holding a blocking lock for the whole rebuild"
            }
            Rule::DetachPartitionBlocking => {
                "DETACH PARTITION without CONCURRENTLY on a table that already has rows"
            }
            Rule::ValidateConstraintBlocking => {
                "VALIDATE CONSTRAINT in the transaction that added the constraint NOT VALID"
            }
            Rule::AttachPartitionScan => {
                "ATTACH PARTITION scanning the partition because its constraints don't imply its \
                 bound, or scanning the default partition"
            }
            Rule::UnvalidatedConstraint => {
                "a constraint left NOT VALID, which typedpg does not rely on until it is validated"
            }
            Rule::TableWithoutPrimaryKey => "a table without a primary key",
            Rule::PolicyWithoutRls => {
                "row-level security policies on a table that does not enable row-level security"
            }
            Rule::RlsWithoutPolicy => "row-level security enabled on a table with no policy",
            Rule::SecurityDefinerWithoutSearchPath => {
                "a SECURITY DEFINER routine without SET search_path"
            }
            Rule::PreferTimestamptz => "a timestamp without time zone column",
            Rule::PreferIdentity => "a serial column instead of an identity column",
            Rule::PreferText => "a varchar(n) or char(n) column instead of text",
            Rule::PreferBigintPk => "an int2 or int4 primary key",
            Rule::PreferJsonb => "a json column instead of jsonb",
            Rule::FetchOneMultipleRows => {
                "fetch_one / fetch_optional on a query not proven to return at most one row"
            }
            Rule::FetchAllSingleRow => "fetch_all on a query that returns at most one row",
            Rule::UnusedReturning => "execute() on a statement whose RETURNING rows are discarded",
            Rule::DeployedQueryBreakage => {
                "a migration that breaks a query of the code deployed at --previous-deployment"
            }
            Rule::JsonStringifyParam => {
                "JSON.stringify(…) passed as a json or jsonb value, which stores a JSON string"
            }
            Rule::CommaJoin => "a FROM list joining relations with commas instead of JOIN … ON",
            Rule::OrdinalReference => {
                "ORDER BY, GROUP BY or DISTINCT ON by an output column's position"
            }
            Rule::BooleanComparison => {
                "a comparison of a boolean value with the literal true or false"
            }
            Rule::InvalidAllow => "a malformed or unknown rule name in a typedpg-lint comment",
            Rule::InternalError => "a typedpg bug: a fix that would have changed the query",
        }
    }

    /// The severity the rule reports when enabled, whether or not it is on by
    /// default.
    pub fn default_severity(self) -> Severity {
        self.default_level().unwrap_or(Severity::Info)
    }

    /// The category the rule belongs to, or `None` for the two meta rules
    /// (`invalid_allow` and `internal_error`).
    pub fn category(self) -> Option<Category> {
        match self {
            Rule::CheckViolation
            | Rule::NullComparison
            | Rule::NotInNullable
            | Rule::ScalarSubqueryMultipleRows
            | Rule::FetchOneMultipleRows
            | Rule::LimitWithoutOrder
            | Rule::UnstableOrder
            | Rule::JsonStringifyParam
            | Rule::DeployedQueryBreakage
            | Rule::LikeUnescapedParam => Some(Category::Correctness),
            Rule::RlsWithoutPolicy
            | Rule::PolicyWithoutRls
            | Rule::SecurityDefinerWithoutSearchPath => Some(Category::Security),
            Rule::TimestampTimezoneMix
            | Rule::FloatEquality
            | Rule::IntegerDivision
            | Rule::LeftJoinNullified
            | Rule::OuterReferenceInSubquery
            | Rule::CartesianJoin
            | Rule::ConstantCondition
            | Rule::SelfAssignment
            | Rule::UnboundedWrite
            | Rule::InsertWithoutColumns
            | Rule::TableWithoutPrimaryKey
            | Rule::UnvalidatedConstraint => Some(Category::Suspicious),
            Rule::LockWithoutTimeout
            | Rule::CreateIndexBlocking
            | Rule::DropIndexBlocking
            | Rule::DetachPartitionBlocking
            | Rule::RebuildBlocking
            | Rule::AlterTableRewrite
            | Rule::SetNotNullScan
            | Rule::AttachPartitionScan
            | Rule::AddConstraintScan
            | Rule::ValidateConstraintBlocking => Some(Category::Locking),
            Rule::FkWithoutIndex
            | Rule::FkTypeMismatch
            | Rule::NonSargablePredicate
            | Rule::RedundantIndex
            | Rule::PreferJsonb => Some(Category::Performance),
            Rule::RedundantAlias
            | Rule::RedundantBinding
            | Rule::RedundantCast
            | Rule::RedundantDistinct
            | Rule::RedundantGroupBy
            | Rule::RedundantJoin
            | Rule::RedundantLimit
            | Rule::RedundantNullCheck
            | Rule::RedundantOrderBy
            | Rule::RenamingBinding
            | Rule::UnusedCte
            | Rule::UnusedReturning
            | Rule::UnreachableCaseBranch
            | Rule::RedundantCountArgument
            | Rule::SimplifiableCase
            | Rule::FetchAllSingleRow => Some(Category::Redundant),
            Rule::CaseWithoutElse
            | Rule::CommaJoin
            | Rule::OrdinalReference
            | Rule::BooleanComparison => Some(Category::Style),
            Rule::PreferBigintPk
            | Rule::PreferIdentity
            | Rule::PreferText
            | Rule::PreferTimestamptz => Some(Category::Pedantic),
            Rule::InvalidAllow | Rule::InternalError => None,
        }
    }

    /// The severity the rule reports unless the configuration overrides it:
    /// its category's default level, or `None` when that level is off. The
    /// two meta rules keep their own levels.
    pub fn default_level(self) -> Option<Severity> {
        match self {
            Rule::InvalidAllow => Some(Severity::Error),
            Rule::InternalError => Some(Severity::Warning),
            _ => self.category().and_then(Category::default_level),
        }
    }
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// An edit to the SQL text, as a fix for a finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlEdit {
    /// The byte range to replace: in the analyzed SQL text for an internal
    /// finding, and in the original query text for a [`Finding`].
    pub range: Range<usize>,
    /// The replacement text.
    pub text: String,
}

/// The language a query is called from: its method names, and the methods the
/// help lines suggest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    TypeScript,
}

/// A method called on a query result, as the caller's source shows it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Call {
    /// What the method does to the query's rows.
    pub method: CallMethod,
    /// The method as written: `fetch_one`, `fetch_one_as`, `fetchOne`,
    /// `fetchValue`, …
    pub name: String,
    /// The language whose spelling [`Self::name`] uses, and whose other
    /// methods the help line suggests.
    pub language: Language,
    /// The `JSON.stringify(…)` calls the caller saw passed, as written, as
    /// the call's values, in source order: what `json_stringify_param`
    /// reads. Empty for Rust.
    pub stringified: Vec<StringifiedValue>,
}

/// Where a call passes a `JSON.stringify(…)` call, written directly (through
/// parentheses and type assertions) as a value: in the parameters object
/// literal of a query call, or in the rows array literal of a COPY.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StringifiedValue {
    /// The value of parameter `$name`: `{ name: JSON.stringify(x) }`.
    Param(String),
    /// An element of the array literal passed as parameter `$name` (an
    /// array parameter, or an `IN $..name` list): `{ name:
    /// [JSON.stringify(x)] }`.
    Element(String),
    /// Field `field` of an object of the array literal passed as the rows
    /// spread `$..spread`: `{ spread: [{ field: JSON.stringify(x) }] }`.
    Field { spread: String, field: String },
    /// Column `name` of an object of the array literal a COPY's rows are:
    /// `copyIn("t (name)").execute(pool, [{ name: JSON.stringify(x) }])`.
    Column(String),
}

/// The method a query result's call has, independent of its spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallMethod {
    /// `fetch_one()` / `fetch_one_as()` / `fetch_value()` (Rust),
    /// `fetchOne()` / `fetchValue()` (TypeScript): fails with `TooManyRows`
    /// on a second row.
    FetchOne,
    /// `fetch_optional()` / `fetch_optional_as()` /
    /// `fetch_value_optional()` (Rust), `fetchOptional()` /
    /// `fetchValueOptional()` (TypeScript): fails with `TooManyRows` on a
    /// second row.
    FetchOptional,
    /// `fetch_all()` / `fetch_all_as()` (Rust), `fetchAll()` (TypeScript).
    FetchAll,
    /// `fetch_stream()` / `fetch_stream_as()` (Rust), `fetchStream()`
    /// (TypeScript): reads every row, one at a time. Streaming is a choice
    /// about memory, not about how many rows to expect, so
    /// `fetch_all_single_row` does not report it.
    FetchStream,
    /// `execute()`: runs the statement and discards its `RETURNING` rows.
    Execute,
}

/// A finding and the call it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallFinding {
    /// The index in the `calls` slice the finding is placed at: a call-site
    /// finding is reported at the method identifier in the calling file.
    /// `None` for a finding in the SQL text.
    pub call: Option<usize>,
    /// For a finding about one of the call's values (`json_stringify_param`),
    /// its index in the call's [`Call::stringified`]: the caller places the
    /// finding at that value instead of the method identifier.
    pub value: Option<usize>,
    pub finding: Finding,
}

/// A lint finding, placed in the original query text or at a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub rule: Rule,
    pub severity: Severity,
    /// The byte range in the query text as the user wrote it (`$name`
    /// parameters and `$..spreads` included), or in the migration file's
    /// text for a [`MigrationFinding`]. A call-site finding's range is empty:
    /// its [`CallFinding::call`] says where the caller places it.
    pub span: Range<usize>,
    pub message: String,
    pub help: Option<String>,
    /// The edits that fix the finding, in the query text as the user wrote
    /// it; empty when the finding has no fix. All edits of one finding are
    /// applied together or not at all, and must not overlap.
    pub fix: Vec<SqlEdit>,
}

impl Finding {
    /// The severity's line in [`render`]'s format:
    /// `error[correctness/null_comparison]`, or `error[invalid_allow]` for
    /// the two rules without a category.
    pub fn label(&self) -> String {
        match self.rule.category() {
            Some(category) => format!("{}[{category}/{}]", self.severity, self.rule),
            None => format!("{}[{}]", self.severity, self.rule),
        }
    }
}

/// Every rule's effective level, and the severity a run fails on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintOptions {
    levels: BTreeMap<Rule, Option<Severity>>,
    fail_on: Severity,
}

impl Default for LintOptions {
    fn default() -> Self {
        Self {
            levels: Rule::ALL
                .into_iter()
                .map(|rule| (rule, rule.default_level()))
                .collect(),
            fail_on: Severity::Error,
        }
    }
}

impl LintOptions {
    /// The options `[package.metadata.typedpg.lint]` (or the TypeScript
    /// config's `lint` object) configures: rules without an override keep
    /// their [`Rule::default_level`] — a category key sets every rule of the
    /// category, a rule key its own rule — and `fail_on` defaults to error.
    /// A rule's own key wins over its category's.
    pub fn from_config(config: &LintConfig) -> Self {
        let mut options = LintOptions {
            fail_on: severity(config.fail_on),
            ..LintOptions::default()
        };
        for (name, level) in &config.levels {
            if let Some(category) = Category::from_name(name) {
                for rule in Rule::ALL
                    .into_iter()
                    .filter(|rule| rule.category() == Some(category))
                {
                    options.levels.insert(rule, level.severity().map(severity));
                }
            }
        }
        for (name, level) in &config.levels {
            if let Some(rule) = Rule::from_name(name) {
                options.levels.insert(rule, level.severity().map(severity));
            }
        }
        options
    }

    /// The severity `rule`'s findings get, or `None` when it is off.
    pub fn level(&self, rule: Rule) -> Option<Severity> {
        self.levels.get(&rule).copied().flatten()
    }

    /// The severity a finding must reach to fail the run.
    pub fn fail_on(&self) -> Severity {
        self.fail_on
    }

    /// The same options with `rule` turned off: a caller that knows a rule
    /// does not apply to one query (its value escapes, so `unused_returning`
    /// cannot be sure every use is an `execute()`) can silence it there.
    pub fn with_rule_off(mut self, rule: Rule) -> Self {
        self.levels.insert(rule, None);
        self
    }
}

/// The configurable rules the migrations' lint ([`lint_migrations`]) and
/// [`deployed_query_breakage`] read: their levels are all of a
/// configuration that changes a migration's findings, with `fail_on`.
pub const MIGRATION_RULES: [Rule; 24] = [
    Rule::CreateIndexBlocking,
    Rule::AddConstraintScan,
    Rule::SetNotNullScan,
    Rule::AlterTableRewrite,
    Rule::LockWithoutTimeout,
    Rule::DropIndexBlocking,
    Rule::RebuildBlocking,
    Rule::DetachPartitionBlocking,
    Rule::ValidateConstraintBlocking,
    Rule::AttachPartitionScan,
    Rule::FkWithoutIndex,
    Rule::RedundantIndex,
    Rule::FkTypeMismatch,
    Rule::UnvalidatedConstraint,
    Rule::TableWithoutPrimaryKey,
    Rule::PolicyWithoutRls,
    Rule::RlsWithoutPolicy,
    Rule::SecurityDefinerWithoutSearchPath,
    Rule::PreferTimestamptz,
    Rule::PreferIdentity,
    Rule::PreferText,
    Rule::PreferBigintPk,
    Rule::PreferJsonb,
    Rule::DeployedQueryBreakage,
];

impl LintOptions {
    /// The levels of [`MIGRATION_RULES`]: two options with the same ones and
    /// the same [`Self::fail_on`] lint migrations alike.
    pub fn migration_levels(&self) -> Vec<(Rule, Option<Severity>)> {
        MIGRATION_RULES
            .iter()
            .map(|rule| (*rule, self.level(*rule)))
            .collect()
    }
}

fn severity(severity: typedpg_core::config::LintSeverity) -> Severity {
    match severity {
        typedpg_core::config::LintSeverity::Info => Severity::Info,
        typedpg_core::config::LintSeverity::Warning => Severity::Warning,
        typedpg_core::config::LintSeverity::Error => Severity::Error,
    }
}

/// A byte range in the analyzed text, before mapping back to the original.
pub(crate) struct RawFinding {
    pub span: Range<usize>,
    pub message: String,
    pub help: Option<String>,
    /// The fixes, with ranges in the analyzed text.
    pub fix: Vec<SqlEdit>,
}

/// A non-comment token of the analyzed text.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tok {
    pub start: usize,
    pub end: usize,
}

/// What the rules see.
pub(crate) struct Ctx<'a> {
    /// The analyzed text (the [`typedpg_analyzer::QueryView`]'s SQL).
    pub sql: &'a str,
    /// The query as written: `$name` parameters as the user named them.
    pub original: &'a str,
    pub tree: &'a typedpg_pg_query::ast::ParseResult,
    /// The non-comment tokens of `sql`, in order.
    pub tokens: &'a [Tok],
    /// The analyzed view, for the facts the analyzer proved (the sublink
    /// nullability the `not_in_nullable` rule reads).
    pub view: &'a typedpg_analyzer::QueryView,
    /// The catalog the query was analyzed against, with the search path it
    /// was analyzed along (the role's, for a query run as one): a rule's
    /// own lookup of an unqualified name finds what the query's did.
    pub catalog: &'a PgCatalog,
}

impl Ctx<'_> {
    /// The text of `span` (in [`Self::sql`]) as the query was written:
    /// what a message quoting the query shows, `$day` rather than the
    /// `$1` it was rewritten to.
    pub(crate) fn written(&self, span: std::ops::Range<usize>) -> &str {
        let span = self.view.original_span(span);
        self.original.get(span).unwrap_or_default().trim()
    }
}

/// Lint `sql` against `catalog`, without a call site.
///
/// Returns the findings in the text as written, or the analysis error
/// exactly as `typedpg check` reports it.
pub fn lint_query(
    catalog: &PgCatalog,
    sql: &str,
    options: &LintOptions,
) -> Result<Vec<Finding>, LocatedError> {
    Ok(lint_query_called(catalog, sql, &[], options)?
        .into_iter()
        .map(|finding| finding.finding)
        .collect())
}

/// [`lint_query`], with the methods the caller saw called on the query.
///
/// The call-site rules (`fetch_one_multiple_rows`, `fetch_all_single_row`,
/// `unused_returning` and `json_stringify_param`) read `calls` and the same
/// [`QueryView`](typedpg_analyzer::QueryView) every other query rule uses,
/// so no query is analyzed twice. Their findings carry the index in `calls`
/// the caller places them at; the caller knows the call's file and span,
/// which a query can have in several files (a `json_stringify_param`
/// finding also carries the index of the call's value it is placed at).
/// Every other finding has `call` `None` and is placed in the query text.
///
/// `unused_returning` is reported only when every call in `calls` is an
/// `execute()`. The caller must leave out a query whose value may be used in
/// ways the calls do not show (passed to another function, exported, …):
/// such a use is not an `execute()` call.
pub fn lint_query_called(
    catalog: &PgCatalog,
    sql: &str,
    calls: &[Call],
    options: &LintOptions,
) -> Result<Vec<CallFinding>, LocatedError> {
    lint_query_called_as(catalog, sql, calls, &[], options)
}

/// [`lint_query_called`], for a query the code runs as `roles` (a call
/// site's `role = "…"`, or the database's configured `roles`), as
/// `typedpg check` and the `sql!` macro analyze it: the analysis as each
/// role must succeed — a role may lack a privilege, or not exist — and
/// resolve the query to the same types, and the rules read the analysis as
/// the first role, whose search path decides what its unqualified names
/// are — and what the rules' own catalog lookups find. Each fix is checked
/// to keep the query's shape as every role. No roles: the plain analysis
/// (the schema owner's).
pub fn lint_query_called_as(
    catalog: &PgCatalog,
    sql: &str,
    calls: &[Call],
    roles: &[String],
    options: &LintOptions,
) -> Result<Vec<CallFinding>, LocatedError> {
    // The catalog as the analysis the rules read saw it: the first role's
    // search path decides what the rules' own lookups of unqualified names
    // find, as it decided the query's.
    let (view, scoped) = match roles {
        [] => (
            catalog.query_view(sql)?,
            std::borrow::Cow::Borrowed(catalog),
        ),
        [first, rest @ ..] => {
            let analysis = catalog.analyze_as_located(sql, first)?;
            for role in rest {
                let other = catalog.analyze_as_located(sql, role)?;
                if let Some(difference) = typedpg_analyzer::first_difference(&analysis, &other) {
                    return Err(LocatedError {
                        error: typedpg_analyzer::AnalyzeError::Invalid(
                            difference.message(first, role),
                        ),
                        offset: None,
                    });
                }
            }
            // `query_view_as`, without checking the privileges again (the
            // analysis as `first` above did) or cloning the catalog twice.
            let scoped = catalog.with_role_search_path(first);
            (scoped.query_view(sql)?, scoped)
        }
    };
    let tokens: Vec<Tok> = typedpg_pg_query::scan(&view.sql)
        .map(|scanned| {
            scanned
                .tokens
                .iter()
                .filter(|token| !matches!(token.token, Token::SqlComment | Token::CComment))
                .filter_map(|token| {
                    Some(Tok {
                        start: usize::try_from(token.start).ok()?,
                        end: usize::try_from(token.end).ok()?,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let (suppressed, mut findings) = suppressions(&view.sql);
    let ctx = Ctx {
        sql: &view.sql,
        original: sql,
        tree: &view.tree,
        tokens: &tokens,
        view: &view,
        catalog: &scoped,
    };
    let mut placed: Vec<CallFinding> = findings
        .drain(..)
        .map(|finding| CallFinding {
            call: None,
            value: None,
            finding,
        })
        .collect();
    for rule in Rule::ALL {
        let Some(severity) = options.level(rule) else {
            continue;
        };
        if suppressed.contains(&rule) {
            continue;
        }
        for raw in rules::findings(rule, &ctx) {
            placed.push(CallFinding {
                call: None,
                value: None,
                finding: Finding {
                    rule,
                    severity,
                    span: raw.span,
                    message: raw.message,
                    help: raw.help,
                    fix: raw.fix,
                },
            });
        }
        placed.extend(
            call_site::findings(rule, &ctx, calls)
                .into_iter()
                .map(|raw| CallFinding {
                    call: raw.call,
                    value: raw.value,
                    finding: Finding {
                        rule,
                        severity,
                        span: raw.finding.span,
                        message: raw.finding.message,
                        help: raw.finding.help,
                        fix: raw.finding.fix,
                    },
                }),
        );
    }
    // The findings in the analyzed text, for the lint oracle.
    #[cfg(feature = "pg_sanity")]
    let raw: Vec<(Rule, Range<usize>, String, Vec<SqlEdit>)> = placed
        .iter()
        .map(|p| {
            (
                p.finding.rule,
                p.finding.span.clone(),
                p.finding.message.clone(),
                p.finding.fix.clone(),
            )
        })
        .collect();
    for finding in &mut placed {
        if finding.call.is_some() {
            // A call-site finding is placed at the method identifier in the
            // calling file; its span is the caller's to fill. Only its fix
            // is in the analyzed SQL.
            finding.finding.span = 0..0;
        } else {
            finding.finding.span = view.original_span(finding.finding.span.clone());
        }
        for edit in &mut finding.finding.fix {
            edit.range = view.original_span(edit.range.clone());
        }
    }
    let mut bugs = Vec::new();
    for placed_finding in &mut placed {
        let finding = &mut placed_finding.finding;
        if finding.fix.is_empty() {
            continue;
        }
        // `unused_returning` drops the RETURNING its call site discards: its
        // fix is the one meant to leave no output column.
        let columns = if finding.rule == Rule::UnusedReturning {
            ExpectedColumns::None
        } else {
            ExpectedColumns::Same
        };
        if let Err(change) =
            fix_keeps_shape(catalog, roles, sql, &view.analyzed, &finding.fix, columns)
        {
            finding.fix.clear();
            let message = format!(
                "typedpg bug: the {} fix would have changed {change}, so it was not offered",
                finding.rule
            );
            // A rule's own tests must never get here.
            if cfg!(test) {
                panic!("{message}: {sql}");
            }
            bugs.push(CallFinding {
                call: placed_finding.call,
                value: placed_finding.value,
                finding: Finding {
                    rule: Rule::InternalError,
                    severity: Severity::Warning,
                    span: finding.span.clone(),
                    message,
                    help: Some(
                        "please report it at https://github.com/cubos/typedpg/issues with this \
                         query"
                            .to_owned(),
                    ),
                    fix: Vec::new(),
                },
            });
        }
    }
    #[cfg(feature = "pg_sanity")]
    if roles.is_empty() {
        let records: Vec<rules::oracle::Record> = raw
            .into_iter()
            .zip(&placed)
            .map(
                |((rule, span, message, fix), placed)| rules::oracle::Record {
                    rule,
                    span,
                    message,
                    fix,
                    written_fix: placed.finding.fix.clone(),
                },
            )
            .collect();
        rules::oracle::check(&ctx, &records);
    }
    placed.extend(bugs);
    // Every finding tells its reader what to do; a rule's test that misses
    // one fails here rather than shipping a bare message.
    #[cfg(test)]
    for placed_finding in &placed {
        assert!(
            placed_finding.finding.help.is_some(),
            "the {} finding has no help: {sql}",
            placed_finding.finding.rule
        );
    }
    // A deterministic order: the query's own findings by position, then the
    // call-site findings by call.
    placed.sort_by(|a, b| {
        (
            a.call.is_some(),
            a.call.unwrap_or(0),
            a.finding.span.start,
            a.finding.span.end,
            a.finding.rule,
        )
            .cmp(&(
                b.call.is_some(),
                b.call.unwrap_or(0),
                b.finding.span.start,
                b.finding.span.end,
                b.finding.rule,
            ))
    });
    Ok(placed)
}

/// Whether `sql` with `fix` applied still analyzes to the same query shape
/// as `original`: the same output columns (name, type, nullability, and
/// the values they are known to take, which the generated types show), the
/// same parameters (name, type, nullability) and the same embeddability.
/// The error says what would have changed.
///
/// A safety net under every rule's own proof that its fix keeps the query's
/// meaning: no rule should ever propose a fix that fails it, so a failure is
/// a typedpg bug. It can't see a change in the rows themselves; that stays
/// each rule's proof to make.
///
/// With `roles`, the edited query is analyzed as each of them, as the
/// original was: every role must still be allowed to run it, and its names
/// resolve along their search paths.
fn fix_keeps_shape(
    catalog: &PgCatalog,
    roles: &[String],
    sql: &str,
    original: &typedpg_analyzer::AnalyzedQuery,
    fix: &[SqlEdit],
    columns: ExpectedColumns,
) -> Result<(), &'static str> {
    let edited = apply_edits(sql, fix).ok_or("the query text (overlapping edits)")?;
    let analyses = if roles.is_empty() {
        vec![catalog.analyze(&edited)]
    } else {
        roles
            .iter()
            .map(|role| catalog.analyze_as(&edited, role))
            .collect()
    };
    for analyzed in analyses {
        let analyzed = analyzed.map_err(|_| "the query into one that doesn't analyze")?;
        same_shape(original, &analyzed, columns)?;
    }
    Ok(())
}

/// Whether `analyzed`, a fixed query's analysis, has the shape of
/// `original` (see [`fix_keeps_shape`]).
fn same_shape(
    original: &typedpg_analyzer::AnalyzedQuery,
    analyzed: &typedpg_analyzer::AnalyzedQuery,
    columns: ExpectedColumns,
) -> Result<(), &'static str> {
    let same_columns = match columns {
        ExpectedColumns::None => analyzed.columns.is_empty(),
        ExpectedColumns::Same => {
            analyzed.columns.len() == original.columns.len()
                && analyzed
                    .columns
                    .iter()
                    .zip(&original.columns)
                    .all(|(a, b)| {
                        a.name == b.name
                            && a.pg_type == b.pg_type
                            && a.nullable == b.nullable
                            && a.refinement == b.refinement
                            && a.elem_refinement == b.elem_refinement
                    })
        }
    };
    if !same_columns {
        return Err("its output columns");
    }
    let same_params =
        analyzed.params.len() == original.params.len()
            && analyzed.params.iter().zip(&original.params).all(|(a, b)| {
                a.name == b.name && a.pg_type == b.pg_type && a.nullable == b.nullable
            });
    if !same_params {
        return Err("its parameters");
    }
    if analyzed.can_run_as_subquery != original.can_run_as_subquery {
        return Err("whether it can run as a subquery");
    }
    Ok(())
}

/// The output columns a fixed query must have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedColumns {
    /// The original query's, unchanged.
    Same,
    /// None: the fix removes a RETURNING whose rows the caller discards.
    None,
}

/// `text` with `edits` applied, or `None` when they overlap or fall outside
/// it.
fn apply_edits(text: &str, edits: &[SqlEdit]) -> Option<String> {
    let mut edits: Vec<&SqlEdit> = edits.iter().collect();
    edits.sort_by_key(|edit| edit.range.start);
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for edit in edits {
        if edit.range.start < at || edit.range.end < edit.range.start {
            return None;
        }
        out.push_str(text.get(at..edit.range.start)?);
        out.push_str(&edit.text);
        at = edit.range.end;
    }
    out.push_str(text.get(at..)?);
    Some(out)
}

/// Whether any finding is at or above the configured `fail_on` severity.
/// Errors from an allow comment always are.
pub fn fails(findings: &[Finding], options: &LintOptions) -> bool {
    findings
        .iter()
        .any(|finding| finding.severity >= options.fail_on)
}

/// The `help:` line of an [`Rule::InvalidAllow`] finding: the valid form,
/// or where the valid rule names are.
pub(crate) fn invalid_allow_help(malformed: bool) -> String {
    if malformed {
        "write `-- typedpg-lint: allow(rule_name, ...)`, with nothing after it".to_owned()
    } else {
        "use a rule's configuration key, e.g. `null_comparison` (docs/lint/README.md lists them \
         all)"
            .to_owned()
    }
}

/// Find the allow comments of `sql`, returning the rules they suppress and
/// the error findings for unknown rule names.
fn suppressions(sql: &str) -> (HashSet<Rule>, Vec<Finding>) {
    let mut suppressed = HashSet::new();
    let mut errors = Vec::new();
    let Ok(scanned) = typedpg_pg_query::scan(sql) else {
        return (suppressed, errors);
    };
    for token in &scanned.tokens {
        if !matches!(token.token, Token::SqlComment | Token::CComment) {
            continue;
        }
        let (Ok(start), Ok(end)) = (usize::try_from(token.start), usize::try_from(token.end))
        else {
            continue;
        };
        let names = match allow_comment(&sql[start..end]) {
            AllowComment::None => continue,
            AllowComment::Allow(names) => names,
            AllowComment::Malformed => {
                errors.push(Finding {
                    rule: Rule::InvalidAllow,
                    severity: Severity::Error,
                    span: start..end,
                    message: "malformed typedpg-lint comment: expected \
                              `typedpg-lint: allow(rule, ...)` and nothing after it"
                        .to_owned(),
                    help: Some(invalid_allow_help(true)),
                    fix: Vec::new(),
                });
                continue;
            }
        };
        for name in names {
            match Rule::from_name(&name) {
                Some(rule) => {
                    suppressed.insert(rule);
                }
                None => {
                    let valid = Rule::ALL
                        .iter()
                        .map(|rule| rule.name())
                        .collect::<Vec<_>>()
                        .join(", ");
                    errors.push(Finding {
                        rule: Rule::InvalidAllow,
                        severity: Severity::Error,
                        span: start..end,
                        message: format!(
                            "unknown lint rule `{name}` in a typedpg-lint allow comment: \
                             expected one of {valid}"
                        ),
                        help: Some(invalid_allow_help(false)),
                        fix: Vec::new(),
                    });
                }
            }
        }
    }
    (suppressed, errors)
}

/// The rules the `typedpg-lint: allow(...)` comments of `sql` suppress.
///
/// A `sql!` template's binding rules run over its Rust source, outside
/// [`lint_query`], so the CLI reads the template's own allow comments
/// through this. Unknown names are not reported here: the query analysis
/// reports them as [`Rule::InvalidAllow`].
pub fn allowed_rules(sql: &str) -> HashSet<Rule> {
    suppressions(sql).0
}

/// Where the comments that trail the statement ending at byte `end` of
/// `sql` end: past its `;` (one) and the comments that start on the line
/// the statement ends on, after it — `DELETE FROM t; -- typedpg-lint:
/// allow(unbounded_write)`. Those comments are the statement's, not the
/// next one's. `end` itself when no comment trails it.
pub fn trailing_comments_end(sql: &str, end: usize) -> usize {
    let bytes = sql.as_bytes();
    let mut i = end;
    let mut tail = end;
    let mut semicolon = false;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\x0c' => i += 1,
            b';' if !semicolon => {
                semicolon = true;
                i += 1;
            }
            // scan.l's `non_newline` is `[^\n\r]`.
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                    i += 1;
                }
                return i;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                // Block comments nest.
                let mut depth = 0usize;
                while i < bytes.len() {
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                tail = i;
            }
            _ => break,
        }
    }
    tail
}

/// What a comment says to the linter.
enum AllowComment {
    /// Not a `typedpg-lint:` comment.
    None,
    /// `typedpg-lint: allow(a, b)`: the rule names as written.
    Allow(Vec<String>),
    /// A `typedpg-lint:` comment that isn't `allow(…)` with nothing after.
    Malformed,
}

/// Read `comment` (with its `--` or `/* */` delimiters).
fn allow_comment(comment: &str) -> AllowComment {
    let inner = if let Some(rest) = comment.strip_prefix("--") {
        rest
    } else if let Some(rest) = comment.strip_prefix("/*") {
        rest.strip_suffix("*/").unwrap_or(rest)
    } else {
        return AllowComment::None;
    };
    let Some(rest) = inner.trim().strip_prefix("typedpg-lint:") else {
        return AllowComment::None;
    };
    let names = rest
        .trim()
        .strip_prefix("allow")
        .map(str::trim_start)
        .and_then(|list| list.strip_prefix('('))
        .and_then(|list| list.strip_suffix(')'));
    match names {
        Some(list) => AllowComment::Allow(
            list.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect(),
        ),
        None => AllowComment::Malformed,
    }
}

/// `path:line:column: severity[category/rule]: message`, and the help line
/// when the finding has one:
///
/// ```text
/// src/users.ts:12:30: error[correctness/null_comparison]: comparison with NULL is never true
///   help: use IS NULL / IS NOT NULL
/// ```
pub fn render(path: &Path, line: u32, column: u32, finding: &Finding) -> String {
    let mut out = format!(
        "{}:{}:{}: {}: {}",
        path.display(),
        line,
        column,
        finding.label(),
        finding.message
    );
    if let Some(help) = &finding.help {
        out.push_str(&format!("\n  help: {help}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use typedpg_analyzer::PgCatalog;
    use typedpg_core::config::{
        LINT_RULES, LintLevel, LintSeverity, RUST_LINT_RULES, TS_LINT_RULES,
    };

    /// Every rule has its page, `docs/lint/<name>.md`, which the SARIF
    /// report links to, and the index lists it.
    #[test]
    fn every_rule_is_documented() {
        let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/lint");
        let index = std::fs::read_to_string(docs.join("README.md")).expect("docs/lint/README.md");
        for rule in Rule::ALL
            .into_iter()
            .chain([Rule::InvalidAllow, Rule::InternalError])
        {
            let page = format!("{}.md", rule.name());
            assert!(docs.join(&page).is_file(), "docs/lint/{page} is missing");
            assert!(
                index.contains(&format!("({page})")),
                "docs/lint/README.md doesn't link {page}"
            );
            assert!(rule.docs_url().ends_with(&format!("/docs/lint/{page}")));
        }
    }

    fn catalog() -> PgCatalog {
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_sql(
                "CREATE TABLE users (id integer PRIMARY KEY, name text, email text);
                 CREATE TABLE posts (id integer PRIMARY KEY, author_id integer, title text);
                 CREATE TABLE \"My Users\" (id integer PRIMARY KEY, name text);",
            )
            .unwrap();
        catalog
    }

    fn lint(catalog: &PgCatalog, sql: &str) -> Vec<Finding> {
        lint_query(catalog, sql, &LintOptions::default()).unwrap()
    }

    /// Whether deleting `remove` (each a substring of `sql`, found from the
    /// left) keeps the query's shape.
    fn keeps_shape(catalog: &PgCatalog, sql: &str, remove: &[&str]) -> bool {
        let original = catalog.analyze(sql).unwrap();
        let fix: Vec<SqlEdit> = remove
            .iter()
            .map(|part| {
                let start = sql.find(part).unwrap();
                SqlEdit {
                    range: start..start + part.len(),
                    text: String::new(),
                }
            })
            .collect();
        fix_keeps_shape(catalog, &[], sql, &original, &fix, ExpectedColumns::Same).is_ok()
    }

    #[test]
    fn a_fix_keeping_the_shape_is_kept() {
        let db = catalog();
        assert!(keeps_shape(
            &db,
            "SELECT DISTINCT id FROM users WHERE id = $id",
            &["DISTINCT "]
        ));
        assert!(keeps_shape(
            &db,
            "SELECT id FROM users WHERE id = $id LIMIT 1",
            &[" LIMIT 1"]
        ));
    }

    #[test]
    fn a_fix_changing_the_shape_is_dropped() {
        let db = catalog();
        // The implicit column name `coalesce` would become `id`.
        assert!(!keeps_shape(
            &db,
            "SELECT COALESCE(id, 0) FROM users",
            &["COALESCE(", ", 0)"]
        ));
        // The bigint result would become integer.
        assert!(!keeps_shape(
            &db,
            "SELECT COALESCE(id, 0::int8) AS v FROM users",
            &["COALESCE(", ", 0::int8)"]
        ));
        // Nullability: name may be NULL, the COALESCE never is.
        assert!(!keeps_shape(
            &db,
            "SELECT COALESCE(name, '') AS v FROM users",
            &["COALESCE(", ", '')"]
        ));
        // A parameter's type.
        assert!(!keeps_shape(
            &db,
            "SELECT id FROM users WHERE id = $id::int8",
            &["::int8"]
        ));
        // A broken query.
        assert!(!keeps_shape(&db, "SELECT id FROM users", &["FROM "]));
        // Overlapping edits.
        let original = db.analyze("SELECT id FROM users").unwrap();
        let overlapping = [
            SqlEdit {
                range: 0..8,
                text: String::new(),
            },
            SqlEdit {
                range: 4..10,
                text: String::new(),
            },
        ];
        assert!(
            fix_keeps_shape(
                &db,
                &[],
                "SELECT id FROM users",
                &original,
                &overlapping,
                ExpectedColumns::Same
            )
            .is_err()
        );
    }

    #[test]
    fn a_fix_dropping_returning_must_leave_no_column() {
        let db = catalog();
        let sql = "DELETE FROM users WHERE id = $id RETURNING id";
        let original = db.analyze(sql).unwrap();
        let start = sql.find(" RETURNING").unwrap();
        let drop_returning = [SqlEdit {
            range: start..sql.len(),
            text: String::new(),
        }];
        assert!(
            fix_keeps_shape(
                &db,
                &[],
                sql,
                &original,
                &drop_returning,
                ExpectedColumns::None
            )
            .is_ok()
        );
        assert!(
            fix_keeps_shape(
                &db,
                &[],
                sql,
                &original,
                &drop_returning,
                ExpectedColumns::Same
            )
            .is_err()
        );
        // Keeping a column is not what such a fix may do.
        let keep = [SqlEdit {
            range: start..start,
            text: String::new(),
        }];
        assert!(fix_keeps_shape(&db, &[], sql, &original, &keep, ExpectedColumns::None).is_err());
    }

    fn options(level: Option<Severity>, fail_on: Option<Severity>) -> LintOptions {
        let mut config = LintConfig::default();
        config.levels.insert(
            "null_comparison".to_owned(),
            match level {
                None => LintLevel::Off,
                Some(Severity::Info) => LintLevel::Info,
                Some(Severity::Warning) => LintLevel::Warning,
                Some(Severity::Error) => LintLevel::Error,
            },
        );
        if let Some(fail_on) = fail_on {
            config.fail_on = match fail_on {
                Severity::Info => LintSeverity::Info,
                Severity::Warning => LintSeverity::Warning,
                Severity::Error => LintSeverity::Error,
            };
        }
        LintOptions::from_config(&config)
    }

    /// The config lists name every rule, each in `Rule::ALL`'s order: the
    /// query, migration, schema and call-site rules in [`LINT_RULES`], the
    /// Rust-only binding rules in [`RUST_LINT_RULES`], the TypeScript-only
    /// rules in [`TS_LINT_RULES`]. The lists are not concatenated in
    /// `Rule::ALL`'s order (the two binding rules come before the new rules),
    /// so each list is checked as a subsequence.
    fn assert_rule_lists_match() {
        let names: Vec<&str> = Rule::ALL.iter().map(|rule| rule.name()).collect();
        let lint: Vec<&str> = names
            .iter()
            .copied()
            .filter(|name| LINT_RULES.contains(name))
            .collect();
        assert_eq!(lint, LINT_RULES);
        let rust: Vec<&str> = names
            .iter()
            .copied()
            .filter(|name| RUST_LINT_RULES.contains(name))
            .collect();
        assert_eq!(rust, RUST_LINT_RULES);
        let ts: Vec<&str> = names
            .iter()
            .copied()
            .filter(|name| TS_LINT_RULES.contains(name))
            .collect();
        assert_eq!(ts, TS_LINT_RULES);
        assert_eq!(
            lint.len() + rust.len() + ts.len(),
            names.len(),
            "a rule is in neither config list"
        );
    }

    #[test]
    fn config_rule_names_match_the_lint_crate() {
        assert_rule_lists_match();
    }

    // ── null_comparison: positive shapes ───────────────────────────────────

    #[test]
    fn null_comparison_every_operator_and_operand_side() {
        let db = catalog();
        for sql in [
            "SELECT id FROM users WHERE id = NULL",
            "SELECT id FROM users WHERE id <> NULL",
            "SELECT id FROM users WHERE id != NULL",
            "SELECT id FROM users WHERE id < NULL",
            "SELECT id FROM users WHERE id > NULL",
            "SELECT id FROM users WHERE id <= NULL",
            "SELECT id FROM users WHERE id >= NULL",
            "SELECT id FROM users WHERE NULL = id",
            "SELECT id FROM users WHERE NULL <> id",
            "SELECT id FROM users WHERE id = NULL::int",
            "SELECT id FROM users WHERE NULL::int < id",
            "SELECT id FROM users WHERE id OPERATOR(pg_catalog.=) NULL",
        ] {
            let findings = lint(&db, sql);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(findings[0].rule, Rule::NullComparison);
            assert_eq!(findings[0].severity, Severity::Error);
            assert_eq!(findings[0].message, "comparison with NULL is never true");
            assert_eq!(
                findings[0].help.as_deref(),
                Some("use IS NULL / IS NOT NULL")
            );
        }
    }

    #[test]
    fn null_comparison_is_found_everywhere() {
        let db = catalog();
        for sql in [
            "SELECT (id = NULL) AS bad FROM users",
            "SELECT id FROM users WHERE id IN (SELECT author_id FROM posts WHERE title = NULL)",
            "WITH bad AS (SELECT id FROM users WHERE name = NULL) SELECT * FROM bad",
            "SELECT u.id FROM users u JOIN posts p ON u.id = p.author_id AND p.title = NULL",
            "SELECT count(*) FROM users GROUP BY email HAVING count(*) = NULL",
            "SELECT CASE WHEN id = NULL THEN 1 ELSE 0 END FROM users",
            "SELECT id FROM users UNION ALL SELECT id FROM posts WHERE author_id = NULL",
            "INSERT INTO posts (id, author_id, title) SELECT id, id, NULL FROM users RETURNING (SELECT id FROM users WHERE email = NULL LIMIT 1)",
            "WITH changed AS (UPDATE posts SET title = 'x' WHERE title = NULL RETURNING id) SELECT * FROM changed",
        ] {
            let findings = lint(&db, sql);
            assert!(
                findings
                    .iter()
                    .any(|finding| finding.rule == Rule::NullComparison),
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn not_in_with_a_null_is_flagged() {
        let db = catalog();
        for sql in [
            "SELECT id FROM users WHERE id NOT IN (1, NULL)",
            "SELECT id FROM users WHERE id NOT IN (NULL::int, 2)",
            "SELECT id FROM users WHERE id NOT IN (SELECT author_id FROM posts) AND id NOT IN (1, 2, NULL)",
        ] {
            let findings = lint(&db, sql);
            let null_findings: Vec<_> = findings
                .iter()
                .filter(|finding| finding.rule == Rule::NullComparison)
                .collect();
            assert_eq!(null_findings.len(), 1, "{sql}: {findings:?}");
            let finding = null_findings[0];
            assert_eq!(
                finding.message,
                "NOT IN with a NULL in the list is never true"
            );
            assert_eq!(
                finding.help.as_deref(),
                Some("remove the NULL from the list")
            );
        }
        let sql = "SELECT id FROM users WHERE id NOT IN (1, NULL)";
        let findings = lint(&db, sql);
        assert_eq!(&sql[findings[0].span.clone()], "id NOT IN (1, NULL)");
    }

    #[test]
    fn simple_case_with_null_is_flagged() {
        let db = catalog();
        let sql = "SELECT CASE id WHEN NULL THEN 'null' ELSE 'other' END FROM users";
        let findings = lint(&db, sql);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].message, "CASE ... WHEN NULL never matches");
        assert_eq!(findings[0].help.as_deref(), Some("use CASE WHEN x IS NULL"));
        assert_eq!(&sql[findings[0].span.clone()], "WHEN NULL");
    }

    #[test]
    fn null_comparison_never_flags_the_safe_forms() {
        let db = catalog();
        for sql in [
            "SELECT id FROM users WHERE email IS NULL",
            "SELECT id FROM users WHERE email IS NOT NULL",
            "SELECT id FROM users WHERE email IS DISTINCT FROM NULL",
            "SELECT id FROM users WHERE email IS NOT DISTINCT FROM NULL",
            "SELECT id FROM users WHERE id IN (1, NULL)",
            "SELECT id FROM users WHERE id NOT IN (1, 2)",
            "SELECT id FROM users WHERE id NOT IN (SELECT author_id FROM posts)",
            "SELECT coalesce(email, NULL) FROM users",
            "SELECT id FROM users WHERE id = ANY(ARRAY[1, 2])",
            "SELECT id FROM users WHERE id = ANY(SELECT author_id FROM posts)",
            "SELECT NULLIF(id, NULL) FROM users",
            "SELECT CASE WHEN email IS NULL THEN 'none' ELSE email END FROM users",
        ] {
            let findings = lint(&db, sql);
            assert!(
                findings
                    .iter()
                    .all(|finding| finding.rule != Rule::NullComparison),
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn spans_are_mapped_past_params_and_spreads() {
        let db = catalog();
        let sql = "SELECT (SELECT count(*) FROM users WHERE id IN $..ids) AS c, \
                   (SELECT id FROM users WHERE id = $id AND email = NULL LIMIT 1) AS n";
        let findings: Vec<Finding> = lint(&db, sql)
            .into_iter()
            .filter(|finding| finding.rule == Rule::NullComparison)
            .collect();
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(&sql[findings[0].span.clone()], "email = NULL");

        let sql = "SELECT id FROM users WHERE name = $name AND id = NULL::bigint";
        let findings = lint(&db, sql);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(&sql[findings[0].span.clone()], "id = NULL::bigint");
    }

    #[test]
    fn null_comparison_only_strips_casts_that_keep_null() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE users (id integer PRIMARY KEY);
             CREATE TYPE marker AS (v integer);
             CREATE FUNCTION marker_int(marker) RETURNS integer
                 LANGUAGE sql AS 'SELECT 1';
             CREATE CAST (marker AS integer) WITH FUNCTION marker_int(marker) AS ASSIGNMENT;
             CREATE TYPE strict_marker AS (v integer);
             CREATE FUNCTION strict_marker_int(strict_marker) RETURNS integer
                 LANGUAGE sql STRICT AS 'SELECT 1';
             CREATE CAST (strict_marker AS integer) WITH FUNCTION strict_marker_int(strict_marker)
                 AS ASSIGNMENT;",
        )
        .unwrap();
        // `marker_int` is CALLED ON NULL INPUT: NULL::marker becomes 1, so
        // `id = NULL::marker::integer` is `id = 1` and does return rows.
        for sql in [
            "SELECT id FROM users WHERE id = NULL::marker::integer",
            "SELECT id FROM users WHERE NULL::marker::integer < id",
            "SELECT CASE id WHEN NULL::marker::integer THEN 1 ELSE 0 END FROM users",
        ] {
            let findings = lint(&db, sql);
            assert!(
                findings
                    .iter()
                    .all(|finding| finding.rule != Rule::NullComparison),
                "{sql}: {findings:?}"
            );
        }
        // A strict cast function maps NULL to NULL: the comparison is still
        // a comparison with NULL.
        for sql in [
            "SELECT id FROM users WHERE id = NULL::strict_marker::integer",
            "SELECT id FROM users WHERE id NOT IN (NULL::strict_marker::integer, 2)",
            "SELECT CASE id WHEN NULL::strict_marker::integer THEN 1 ELSE 0 END FROM users",
        ] {
            let findings = lint(&db, sql);
            assert!(
                findings
                    .iter()
                    .any(|finding| finding.rule == Rule::NullComparison),
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn non_strict_user_operator_is_not_flagged() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TYPE weird AS (v integer);
             CREATE FUNCTION weird_eq(weird, weird) RETURNS boolean
                 LANGUAGE sql AS 'SELECT true';
             CREATE OPERATOR = (LEFTARG = weird, RIGHTARG = weird, FUNCTION = weird_eq);",
        )
        .unwrap();
        // The built-in `=` stays strict; the user-defined one is CALLED ON
        // NULL INPUT, so the name `=` is not trusted.
        let findings = lint(&db, "SELECT NULL::weird = NULL::weird");
        assert!(
            findings
                .iter()
                .all(|finding| finding.rule != Rule::NullComparison),
            "{findings:?}"
        );
        // The user-defined `=` is for `weird` alone: a comparison that
        // resolves to the built-in strict `=` is still never true, and one
        // through the user's `<>`-less type (`NOT IN`) or a simple CASE over
        // integers too.
        for sql in [
            "SELECT 1 = NULL",
            "SELECT 1 WHERE 1 NOT IN (2, NULL)",
            "SELECT CASE 1 WHEN NULL THEN 1 ELSE 0 END",
        ] {
            let findings = lint(&db, sql);
            assert!(
                findings
                    .iter()
                    .any(|finding| finding.rule == Rule::NullComparison),
                "{sql}: {findings:?}"
            );
        }
        // A simple CASE over `weird` compares with the non-strict `=`.
        let findings = lint(&db, "SELECT CASE NULL::weird WHEN NULL THEN 1 ELSE 0 END");
        assert!(
            findings
                .iter()
                .all(|finding| finding.rule != Rule::NullComparison),
            "{findings:?}"
        );
    }

    #[test]
    fn non_strict_user_not_equal_is_not_flagged_in_not_in() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TYPE weird AS (v integer);
             CREATE FUNCTION weird_ne(weird, weird) RETURNS boolean
                 LANGUAGE sql AS 'SELECT true';
             CREATE OPERATOR <> (LEFTARG = weird, RIGHTARG = weird, FUNCTION = weird_ne);",
        )
        .unwrap();
        let findings = lint(
            &db,
            "SELECT 1 WHERE ROW(1)::weird NOT IN (ROW(2)::weird, NULL)",
        );
        assert!(
            findings
                .iter()
                .all(|finding| finding.rule != Rule::NullComparison),
            "{findings:?}"
        );
        let findings = lint(&db, "SELECT 1 WHERE 1 NOT IN (2, NULL)");
        assert!(
            findings
                .iter()
                .any(|finding| finding.rule == Rule::NullComparison),
            "{findings:?}"
        );
    }

    // ── unbounded_write ────────────────────────────────────────────────────

    #[test]
    fn unbounded_write_is_flagged_everywhere() {
        let db = catalog();
        for (sql, message) in [
            (
                "UPDATE users SET name = 'x'",
                "UPDATE without WHERE changes every row of users",
            ),
            (
                "DELETE FROM users",
                "DELETE without WHERE removes every row of users",
            ),
            (
                "WITH gone AS (DELETE FROM posts RETURNING id) SELECT * FROM gone",
                "DELETE without WHERE removes every row of posts",
            ),
            (
                "WITH changed AS (UPDATE public.users SET name = 'x' RETURNING id) SELECT * FROM changed",
                "UPDATE without WHERE changes every row of public.users",
            ),
            (
                "UPDATE \"My Users\" SET name = 'x'",
                "UPDATE without WHERE changes every row of \"My Users\"",
            ),
        ] {
            let findings = lint(&db, sql);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(findings[0].rule, Rule::UnboundedWrite);
            assert_eq!(findings[0].message, message);
            assert_eq!(
                findings[0].help.as_deref(),
                Some(
                    "add a WHERE clause, or allow it with -- typedpg-lint: \
                     allow(unbounded_write)"
                )
            );
        }
        let findings = lint(&db, "UPDATE users SET name = 'x'");
        assert_eq!(
            &"UPDATE users SET name = 'x'"[findings[0].span.clone()],
            "UPDATE users"
        );
    }

    #[test]
    fn bounded_writes_are_not_flagged() {
        let db = catalog();
        for sql in [
            "UPDATE users SET name = 'x' WHERE id = 1",
            "DELETE FROM users WHERE id = 1",
            "UPDATE users SET name = 'x' WHERE CURRENT OF some_cursor",
            "WITH changed AS (UPDATE users SET name = 'x' WHERE id = 1 RETURNING id) SELECT * FROM changed",
            "DELETE FROM users USING posts WHERE users.id = posts.author_id",
        ] {
            let findings = lint(&db, sql);
            assert!(
                findings
                    .iter()
                    .all(|finding| finding.rule != Rule::UnboundedWrite),
                "{sql}: {findings:?}"
            );
        }
    }

    // ── suppression ────────────────────────────────────────────────────────

    #[test]
    fn allow_comments_suppress_rules() {
        let db = catalog();
        for sql in [
            "-- typedpg-lint: allow(null_comparison)\nSELECT id FROM users WHERE email = NULL",
            "/* typedpg-lint: allow(null_comparison) */ SELECT id FROM users WHERE email = NULL",
            "SELECT id FROM users /* typedpg-lint: allow(null_comparison) */ WHERE email = NULL",
            "-- typedpg-lint: allow(null_comparison, unbounded_write)\nUPDATE users SET email = NULL",
        ] {
            let findings = lint(&db, sql);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
    }

    #[test]
    fn allowed_rules_reads_the_allow_comments() {
        assert_eq!(
            allowed_rules("-- typedpg-lint: allow(redundant_binding, renaming_binding)\nSELECT 1"),
            HashSet::from([Rule::RedundantBinding, Rule::RenamingBinding])
        );
        assert!(allowed_rules("SELECT 1").is_empty());
    }

    #[test]
    fn a_dash_comment_inside_a_string_is_not_a_comment() {
        let db = catalog();
        let sql = "SELECT '-- typedpg-lint: allow(null_comparison)' AS s, id \
                   FROM users WHERE email = NULL";
        let findings = lint(&db, sql);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].rule, Rule::NullComparison);
    }

    #[test]
    fn unknown_rule_in_allow_is_an_error_and_suppresses_nothing() {
        let db = catalog();
        let sql = "-- typedpg-lint: allow(no_such_rule)\nSELECT id FROM users WHERE email = NULL";
        let findings = lint(&db, sql);
        assert_eq!(findings.len(), 2, "{findings:?}");
        let error = findings
            .iter()
            .find(|finding| finding.rule == Rule::InvalidAllow)
            .unwrap();
        assert_eq!(error.severity, Severity::Error);
        assert!(error.message.contains("unknown lint rule `no_such_rule`"));
        assert!(error.message.contains("null_comparison, unbounded_write"));
        assert!(
            findings
                .iter()
                .any(|finding| finding.rule == Rule::NullComparison)
        );
        // Always fails, whatever `fail_on` says — it cannot be configured.
        assert!(fails(
            &findings,
            &options(Some(Severity::Error), Some(Severity::Error))
        ));
    }

    #[test]
    fn malformed_allow_comment_is_an_error_and_suppresses_nothing() {
        let db = catalog();
        for sql in [
            "-- typedpg-lint: allow(null_comparison) -- known\nSELECT id FROM users WHERE email = NULL",
            "-- typedpg-lint: alow(null_comparison)\nSELECT id FROM users WHERE email = NULL",
            "/* typedpg-lint: allow null_comparison */ SELECT id FROM users WHERE email = NULL",
        ] {
            let findings = lint(&db, sql);
            assert_eq!(findings.len(), 2, "{sql}: {findings:?}");
            let error = findings
                .iter()
                .find(|finding| finding.rule == Rule::InvalidAllow)
                .unwrap();
            assert!(
                error.message.starts_with("malformed typedpg-lint comment"),
                "{sql}: {error:?}"
            );
            assert!(
                findings
                    .iter()
                    .any(|finding| finding.rule == Rule::NullComparison),
                "{sql}: {findings:?}"
            );
        }
        // Other comments are not the linter's.
        let findings = lint(&db, "-- typedpg lint\nSELECT id FROM users");
        assert!(findings.is_empty(), "{findings:?}");
    }

    // ── levels and fail_on ─────────────────────────────────────────────────

    #[test]
    fn levels_override_and_turn_rules_off() {
        let db = catalog();
        let sql = "SELECT id FROM users WHERE email = NULL";
        let warning = lint_query(&db, sql, &options(Some(Severity::Warning), None)).unwrap();
        assert_eq!(warning.len(), 1);
        assert_eq!(warning[0].severity, Severity::Warning);
        let info = lint_query(&db, sql, &options(Some(Severity::Info), None)).unwrap();
        assert_eq!(info[0].severity, Severity::Info);
        let off = lint_query(&db, sql, &options(None, None)).unwrap();
        assert!(off.is_empty());
    }

    #[test]
    fn fail_on_decides_the_exit_status() {
        let db = catalog();
        let sql = "SELECT id FROM users WHERE email = NULL";
        let warning = lint_query(&db, sql, &options(Some(Severity::Warning), None)).unwrap();
        assert!(!fails(
            &warning,
            &options(Some(Severity::Warning), Some(Severity::Error))
        ));
        assert!(fails(
            &warning,
            &options(Some(Severity::Warning), Some(Severity::Warning))
        ));
        assert!(fails(
            &warning,
            &options(Some(Severity::Warning), Some(Severity::Info))
        ));
        assert!(!fails(&[], &options(None, Some(Severity::Info))));
    }

    #[test]
    fn render_and_summary_match_the_cli_format() {
        let finding = Finding {
            rule: Rule::NullComparison,
            severity: Severity::Error,
            span: 0..1,
            message: "comparison with NULL is never true".to_owned(),
            help: Some("use IS NULL / IS NOT NULL".to_owned()),
            fix: Vec::new(),
        };
        assert_eq!(
            render(Path::new("src/users.ts"), 12, 30, &finding),
            "src/users.ts:12:30: error[correctness/null_comparison]: comparison with NULL is never true\n  \
             help: use IS NULL / IS NOT NULL"
        );
        let mut warning = finding.clone();
        warning.severity = Severity::Warning;
        let mut info = finding.clone();
        info.severity = Severity::Info;
        info.help = None;
        let entry = |finding: Finding| report::Entry {
            path: "src/users.ts".to_owned(),
            start: report::Position {
                line: 12,
                column: 30,
            },
            end: report::Position {
                line: 12,
                column: 36,
            },
            finding,
            origin: None,
        };
        let report = report::Report {
            entries: vec![entry(finding), entry(warning), entry(info)],
            ..report::Report::default()
        };
        assert_eq!(
            report.summary(),
            "typedpg lint: 1 error, 1 warning, 1 info\n  checked 0 queries and 0 migrations in \
             0.00s\n  by category: correctness 3\n  ✖ failed: 1 finding at or above fail_on (error)"
        );
    }

    #[test]
    fn analysis_errors_come_back_as_errors() {
        let db = catalog();
        let error = lint_query(&db, "SELECT nope FROM users", &LintOptions::default()).unwrap_err();
        assert!(error.error.to_string().contains("column \"nope\""));
        assert!(error.offset.is_some());
    }

    #[test]
    fn rule_names_round_trip() {
        for rule in Rule::ALL {
            assert_eq!(Rule::from_name(rule.name()), Some(rule));
        }
        assert_eq!(Rule::from_name("invalid_allow"), None);
        assert_eq!(Rule::from_name("nope"), None);
        assert_eq!(Rule::InvalidAllow.name(), "invalid_allow");
        assert_eq!(Rule::InvalidAllow.default_severity(), Severity::Error);
    }

    #[test]
    fn every_rule_has_exactly_one_category() {
        let mut counts = BTreeMap::new();
        for rule in Rule::ALL {
            let category = rule
                .category()
                .unwrap_or_else(|| panic!("{rule} has no category"));
            *counts.entry(category).or_insert(0) += 1;
            assert_eq!(rule.default_level(), category.default_level(), "{rule}");
            assert_eq!(Category::from_name(category.name()), Some(category));
        }
        for category in Category::ALL {
            assert!(counts.contains_key(&category), "{category} has no rule");
        }
        assert_eq!(Rule::InvalidAllow.category(), None);
        assert_eq!(Rule::InternalError.category(), None);
    }

    #[test]
    fn a_category_key_sets_its_rules_and_a_rule_key_wins() {
        let mut config = LintConfig::default();
        config.levels.insert("style".to_owned(), LintLevel::Error);
        config
            .levels
            .insert("boolean_comparison".to_owned(), LintLevel::Off);
        config.levels.insert("pedantic".to_owned(), LintLevel::Info);
        let options = LintOptions::from_config(&config);
        // The category's level, at error for its other rules.
        assert_eq!(options.level(Rule::CommaJoin), Some(Severity::Error));
        assert_eq!(options.level(Rule::CaseWithoutElse), Some(Severity::Error));
        assert_eq!(options.level(Rule::OrdinalReference), Some(Severity::Error));
        // The rule's own key wins.
        assert_eq!(options.level(Rule::BooleanComparison), None);
        // A pedantic rule enabled through its category gets its level.
        assert_eq!(options.level(Rule::PreferText), Some(Severity::Info));
        // A rule the category doesn't name keeps its own default.
        assert_eq!(options.level(Rule::NullComparison), Some(Severity::Error));
        assert_eq!(options.level(Rule::RedundantLimit), Some(Severity::Info));
    }

    #[test]
    fn off_rules_default_off_and_enable_with_a_level() {
        let options = LintOptions::default();
        for rule in [
            Rule::PreferTimestamptz,
            Rule::PreferIdentity,
            Rule::PreferText,
            Rule::PreferBigintPk,
        ] {
            assert_eq!(rule.default_level(), None, "{rule}");
            assert_eq!(rule.default_severity(), Severity::Info, "{rule}");
            assert_eq!(options.level(rule), None, "{rule}");
        }
        let mut config = LintConfig::default();
        config
            .levels
            .insert("prefer_timestamptz".to_owned(), LintLevel::Warning);
        let options = LintOptions::from_config(&config);
        assert_eq!(
            options.level(Rule::PreferTimestamptz),
            Some(Severity::Warning)
        );
    }

    // ── not_in_nullable ────────────────────────────────────────────────────

    fn not_in_findings(db: &PgCatalog, sql: &str) -> Vec<Finding> {
        lint(db, sql)
            .into_iter()
            .filter(|finding| finding.rule == Rule::NotInNullable)
            .collect()
    }

    #[test]
    fn not_in_nullable_reports_the_nullable_side() {
        let db = catalog();
        let cases = [
            (
                "SELECT id FROM users WHERE email NOT IN (SELECT id::text FROM users)",
                "NOT IN (SELECT …) returns no rows for a NULL left side when the subquery \
                 returns any row",
            ),
            (
                "SELECT id FROM users WHERE id NOT IN (SELECT author_id FROM posts)",
                "NOT IN (SELECT …) returns no rows when the subquery returns a NULL",
            ),
            (
                "SELECT id FROM users WHERE email NOT IN (SELECT title FROM posts)",
                "NOT IN (SELECT …) returns no rows for a NULL left side when the subquery \
                 returns any row, or when the subquery returns a NULL",
            ),
        ];
        for (sql, message) in cases {
            let findings = not_in_findings(&db, sql);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(findings[0].severity, Severity::Error);
            assert_eq!(findings[0].message, message);
            assert_eq!(
                findings[0].help.as_deref(),
                Some("use NOT EXISTS (SELECT 1 FROM … WHERE …), or make both sides NOT NULL")
            );
        }
        let sql = "SELECT id FROM users WHERE email NOT IN (SELECT title FROM posts)";
        let findings = not_in_findings(&db, sql);
        assert_eq!(
            &sql[findings[0].span.clone()],
            "email NOT IN (SELECT title FROM posts)"
        );
    }

    #[test]
    fn not_in_nullable_accepts_proven_non_null_sides() {
        let db = catalog();
        for sql in [
            "SELECT id FROM users WHERE id NOT IN (SELECT id FROM posts)",
            "SELECT id FROM users WHERE id NOT IN (SELECT author_id FROM posts WHERE author_id IS NOT NULL)",
            "SELECT id FROM users WHERE id::text NOT IN (SELECT title FROM posts WHERE title IS NOT NULL)",
        ] {
            let findings = not_in_findings(&db, sql);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
        // The WHERE proves a select-list left side non-NULL, whether or not
        // the subquery holds a parameter.
        for sql in [
            "SELECT email NOT IN (SELECT title FROM posts WHERE title IS NOT NULL) AS b \
             FROM users WHERE email IS NOT NULL",
            "SELECT email NOT IN (SELECT title FROM posts WHERE title IS NOT NULL AND id = $p) \
             AS b FROM users WHERE email IS NOT NULL",
        ] {
            let findings = not_in_findings(&db, sql);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
        // The left side may still be NULL.
        let sql = "SELECT id FROM users WHERE email NOT IN (SELECT 'x')";
        assert_eq!(
            not_in_findings(&db, sql)[0].message,
            "NOT IN (SELECT …) returns no rows for a NULL left side when the subquery returns \
             any row"
        );
        // A NOT NULL column on each side is enough for the row form.
        let sql =
            "SELECT id FROM users WHERE (id, id::text) NOT IN (SELECT id, id::text FROM users)";
        assert!(not_in_findings(&db, sql).is_empty(), "{sql}");
        // Row-valued NOT IN compares field by field: a NULL in one output
        // column does not suppress a row whose other fields differ.
        for sql in [
            "SELECT id FROM users WHERE (id, email) NOT IN (SELECT id, title FROM posts)",
            "SELECT id FROM users WHERE (id, email) NOT IN (SELECT 2, NULL::text)",
        ] {
            assert!(not_in_findings(&db, sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn not_in_nullable_ignores_lists_and_other_operators() {
        let db = catalog();
        for sql in [
            "SELECT id FROM users WHERE id NOT IN (1, NULL)",
            "SELECT id FROM users WHERE id NOT IN (1, 2)",
            "SELECT id FROM users WHERE id = ANY (SELECT author_id FROM posts)",
            "SELECT id FROM users WHERE id NOT IN (SELECT id FROM posts)",
        ] {
            assert!(
                not_in_findings(&db, sql).is_empty(),
                "{sql}: {:?}",
                not_in_findings(&db, sql)
            );
        }
    }

    #[test]
    fn not_equal_all_has_the_not_in_trap() {
        let db = catalog();
        let cases = [
            (
                "SELECT id FROM users WHERE id <> ALL (SELECT author_id FROM posts)",
                "<> ALL (SELECT …) returns no rows when the subquery returns a NULL",
                "id <> ALL (SELECT author_id FROM posts)",
            ),
            (
                "SELECT id FROM users WHERE lower(email) != ALL (SELECT title FROM posts)",
                "<> ALL (SELECT …) returns no rows for a NULL left side when the subquery \
                 returns any row, or when the subquery returns a NULL",
                "lower(email) != ALL (SELECT title FROM posts)",
            ),
        ];
        for (sql, message, span) in cases {
            let findings = not_in_findings(&db, sql);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(findings[0].message, message);
            assert_eq!(&sql[findings[0].span.clone()], span);
        }
        for sql in [
            // Both sides NOT NULL.
            "SELECT id FROM users WHERE id <> ALL (SELECT id FROM posts)",
            // `NOT (x <> ALL …)` is TRUE when some comparison is FALSE.
            "SELECT id FROM users WHERE NOT (id <> ALL (SELECT author_id FROM posts))",
            // Other operators and quantifiers.
            "SELECT id FROM users WHERE id < ALL (SELECT author_id FROM posts)",
            "SELECT id FROM users WHERE id <> ANY (SELECT author_id FROM posts)",
            "SELECT id FROM users WHERE id = ALL (SELECT author_id FROM posts)",
        ] {
            let findings = not_in_findings(&db, sql);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
    }

    #[test]
    fn not_in_nullable_ignores_non_strict_comparisons() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TYPE weird AS (v integer);
             CREATE FUNCTION weird_eq(weird, weird) RETURNS boolean
                 LANGUAGE sql AS 'SELECT coalesce($1 = $2, false)';
             CREATE FUNCTION weird_ne(weird, weird) RETURNS boolean
                 LANGUAGE sql AS 'SELECT coalesce($1 <> $2, true)';
             CREATE OPERATOR = (LEFTARG = weird, RIGHTARG = weird, FUNCTION = weird_eq);
             CREATE OPERATOR <> (LEFTARG = weird, RIGHTARG = weird, FUNCTION = weird_ne);
             CREATE TABLE things (w weird);
             CREATE TYPE plain AS (v integer);
             CREATE FUNCTION plain_eq(plain, plain) RETURNS boolean
                 LANGUAGE sql STRICT AS 'SELECT $1.v = $2.v';
             CREATE FUNCTION plain_ne(plain, plain) RETURNS boolean
                 LANGUAGE sql STRICT AS 'SELECT $1.v <> $2.v';
             CREATE OPERATOR = (LEFTARG = plain, RIGHTARG = plain, FUNCTION = plain_eq);
             CREATE OPERATOR <> (LEFTARG = plain, RIGHTARG = plain, FUNCTION = plain_ne);
             CREATE TABLE others (p plain);",
        )
        .unwrap();
        for sql in [
            "SELECT 1 FROM things WHERE w NOT IN (SELECT w FROM things)",
            "SELECT 1 FROM things WHERE w <> ALL (SELECT w FROM things)",
        ] {
            let findings = not_in_findings(&db, sql);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
        // The same over STRICT operators is the trap.
        for sql in [
            "SELECT 1 FROM others WHERE p NOT IN (SELECT p FROM others)",
            "SELECT 1 FROM others WHERE p <> ALL (SELECT p FROM others)",
        ] {
            let findings = not_in_findings(&db, sql);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
        }
    }

    #[test]
    fn query_view_collects_sublink_facts_without_leaking_from_analyze() {
        let db = catalog();
        // A plain analyze records nothing: the next view still finds its own
        // fact, and a view without a sublink finds none.
        db.analyze("SELECT id FROM users WHERE email NOT IN (SELECT title FROM posts)")
            .unwrap();
        let view = db
            .query_view("SELECT id FROM users WHERE email NOT IN (SELECT title FROM posts)")
            .unwrap();
        let location = view
            .tree
            .nodes()
            .find_map(|(node, _)| match node {
                typedpg_pg_query::NodeRef::SubLink(sub) => Some(sub.location),
                _ => None,
            })
            .unwrap();
        assert!(view.sublink_nullability(location).is_some());
        let view = db.query_view("SELECT id FROM users").unwrap();
        assert!(view.sublink_nullability(0).is_none());
    }

    // ── migration rules ────────────────────────────────────────────────────

    const BASE: &str = r#"
        CREATE TABLE users (
            id integer PRIMARY KEY,
            name text NOT NULL,
            email text,
            v varchar(10),
            b varbit(10),
            n numeric(10,2),
            txt text,
            i integer
        );
        CREATE TABLE posts (id integer PRIMARY KEY, author_id integer, title text);
        CREATE TABLE comments (id integer PRIMARY KEY, post_id integer);
        CREATE TABLE parents (a integer, b integer, PRIMARY KEY (a, b));
        CREATE TABLE pairs (id integer PRIMARY KEY, a integer, b integer, c integer);
        CREATE TABLE constrained (id integer PRIMARY KEY, x integer);
    "#;

    fn migrations(
        files: &[(&str, &str, MigrationLint)],
        use_transaction: bool,
    ) -> Vec<MigrationFinding> {
        let files: Vec<MigrationFile> = files
            .iter()
            .map(|(path, sql, lint)| MigrationFile {
                path: (*path).to_owned(),
                sql: (*sql).to_owned(),
                lint: *lint,
            })
            .collect();
        lint_migrations(&files, use_transaction, &LintOptions::default())
            .unwrap()
            .findings
    }

    fn second(sql: &str) -> Vec<MigrationFinding> {
        migrations(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                ("002_change.sql", sql, MigrationLint::All),
            ],
            true,
        )
    }

    fn only(findings: &[MigrationFinding], rule: Rule) -> Vec<MigrationFinding> {
        findings
            .iter()
            .filter(|finding| finding.finding.rule == rule)
            .cloned()
            .collect()
    }

    #[test]
    fn migration_rules_ignore_tables_created_in_the_same_file() {
        let findings = migrations(
            &[(
                "001_all.sql",
                &format!(
                    "{BASE}
                     CREATE INDEX users_email_idx ON users (email);
                     ALTER TABLE users ALTER COLUMN i TYPE bigint;
                     ALTER TABLE users ALTER COLUMN email SET NOT NULL;
                     ALTER TABLE posts ADD CONSTRAINT posts_author_fk
                         FOREIGN KEY (author_id) REFERENCES users (id);"
                ),
                MigrationLint::All,
            )],
            true,
        );
        for rule in [
            Rule::CreateIndexBlocking,
            Rule::AddConstraintScan,
            Rule::SetNotNullScan,
            Rule::AlterTableRewrite,
        ] {
            assert!(only(&findings, rule).is_empty(), "{rule}: {findings:?}");
        }
    }

    #[test]
    fn create_index_blocking_reports_only_non_concurrent_indexes() {
        let findings = second("CREATE INDEX users_email_idx ON users (email);");
        assert_eq!(only(&findings, Rule::CreateIndexBlocking).len(), 1);
        assert_eq!(
            only(&findings, Rule::CreateIndexBlocking)[0]
                .finding
                .message,
            "CREATE INDEX without CONCURRENTLY blocks writes on public.users for the whole build"
        );
        let findings = migrations(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_change.sql",
                    "-- no-transaction\nCREATE INDEX CONCURRENTLY users_email_idx ON users (email);",
                    MigrationLint::All,
                ),
            ],
            true,
        );
        assert!(only(&findings, Rule::CreateIndexBlocking).is_empty());
        let findings = migrations(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_change.sql",
                    "CREATE INDEX CONCURRENTLY users_email_idx ON users (email);",
                    MigrationLint::All,
                ),
            ],
            false,
        );
        assert!(only(&findings, Rule::CreateIndexBlocking).is_empty());
    }

    #[test]
    fn add_constraint_scan_reports_foreign_keys_and_checks() {
        for sql in [
            "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) REFERENCES users (id);",
            "ALTER TABLE posts ADD CONSTRAINT posts_title_check CHECK (title <> '');",
            "ALTER TABLE posts ADD COLUMN title_len integer CHECK (title_len >= 0);",
            // A new column with values to validate (a DEFAULT, or a
            // GENERATED expression, whose expression PostgreSQL keeps as
            // `raw_default`) still scans.
            "ALTER TABLE posts ADD COLUMN user_id integer DEFAULT 1 REFERENCES users (id);",
            "ALTER TABLE posts ADD COLUMN user_id integer GENERATED ALWAYS AS (author_id * 2) STORED REFERENCES users (id);",
            // `serial` expands to a `nextval` DEFAULT, so it has values to
            // check. `DEFAULT NULL` is still a `raw_default`, so it does not
            // let PostgreSQL skip the scan either.
            "ALTER TABLE posts ADD COLUMN user_id serial REFERENCES users (id);",
            "ALTER TABLE posts ADD COLUMN user_id bigserial REFERENCES users (id);",
            "ALTER TABLE posts ADD COLUMN user_id smallserial REFERENCES users (id);",
            "ALTER TABLE posts ADD COLUMN user_id integer DEFAULT NULL REFERENCES users (id);",
            // A defaulted column's own foreign key scans, whatever the
            // other columns are.
            "ALTER TABLE posts ADD COLUMN parent_id integer REFERENCES users (id), \
             ADD COLUMN p2 integer DEFAULT 7 REFERENCES users (id);",
        ] {
            let findings = second(sql);
            assert_eq!(
                only(&findings, Rule::AddConstraintScan).len(),
                1,
                "{sql}: {findings:?}"
            );
        }
        // A foreign key on a column added by the same statement with no
        // DEFAULT has only NULL values to check: PostgreSQL does not scan.
        // An identity column does not set `raw_default` either, so
        // PostgreSQL creates its FK with `skip_validation` as well.
        // `skipValidation` is decided per ADD COLUMN subcommand: another
        // column's default, or another foreign key, in the same statement
        // does not make this column's foreign key scan.
        for sql in [
            "ALTER TABLE posts ADD COLUMN user_id integer REFERENCES users (id);",
            "ALTER TABLE posts ADD COLUMN user_id integer GENERATED BY DEFAULT AS IDENTITY REFERENCES users (id);",
            "ALTER TABLE posts ADD COLUMN parent_id integer REFERENCES users (id), \
             ADD COLUMN x integer DEFAULT 1;",
            "ALTER TABLE posts ADD COLUMN x integer DEFAULT 1, \
             ADD COLUMN parent_id integer REFERENCES users (id);",
            "ALTER TABLE posts ADD COLUMN parent_id integer REFERENCES users (id), \
             ADD COLUMN x serial;",
        ] {
            let findings = second(sql);
            assert!(
                only(&findings, Rule::AddConstraintScan).is_empty(),
                "{sql}: {findings:?}"
            );
        }
        for sql in [
            "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) REFERENCES users (id) NOT VALID;",
            "ALTER TABLE posts ADD CONSTRAINT posts_title_check CHECK (title <> '') NOT VALID;",
        ] {
            let findings = second(sql);
            assert!(
                only(&findings, Rule::AddConstraintScan).is_empty(),
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn set_not_null_scan_accepts_a_validated_check() {
        let findings = second("ALTER TABLE users ALTER COLUMN email SET NOT NULL;");
        assert_eq!(only(&findings, Rule::SetNotNullScan).len(), 1);
        for sql in [
            "ALTER TABLE users ADD CONSTRAINT users_email_nn CHECK (email IS NOT NULL);
             ALTER TABLE users ALTER COLUMN email SET NOT NULL;",
            "ALTER TABLE users ADD CONSTRAINT users_email_nn CHECK (i IS NOT NULL AND email IS NOT NULL);
             ALTER TABLE users ALTER COLUMN email SET NOT NULL;",
            "ALTER TABLE users ADD CONSTRAINT users_email_nn CHECK (email IS NOT NULL) NOT VALID;
             ALTER TABLE users VALIDATE CONSTRAINT users_email_nn;
             ALTER TABLE users ALTER COLUMN email SET NOT NULL;",
        ] {
            let findings = second(sql);
            assert!(
                only(&findings, Rule::SetNotNullScan).is_empty(),
                "{sql}: {findings:?}"
            );
        }
        // A NO INHERIT check holds on every row of the table itself:
        // PostgreSQL proves the column with it.
        let findings = second(
            "ALTER TABLE users ADD CONSTRAINT users_email_nn CHECK (email IS NOT NULL) NO INHERIT;
             ALTER TABLE users ALTER COLUMN email SET NOT NULL;",
        );
        assert!(only(&findings, Rule::SetNotNullScan).is_empty());
        // An unvalidated check proves nothing, and neither does a NOT
        // ENFORCED one (which PostgreSQL does not enforce at all).
        for sql in [
            "ALTER TABLE users ADD CONSTRAINT users_email_nn CHECK (email IS NOT NULL) NOT VALID;
             ALTER TABLE users ALTER COLUMN email SET NOT NULL;",
            "ALTER TABLE users ADD CONSTRAINT users_email_nn CHECK (email IS NOT NULL) NOT ENFORCED;
             ALTER TABLE users ALTER COLUMN email SET NOT NULL;",
        ] {
            let findings = second(sql);
            assert_eq!(only(&findings, Rule::SetNotNullScan).len(), 1, "{sql}");
        }
    }

    #[test]
    fn alter_table_rewrite_reports_rewriting_changes() {
        for sql in [
            "ALTER TABLE users ALTER COLUMN i TYPE bigint;",
            "ALTER TABLE users ALTER COLUMN v TYPE varchar(5) USING v::varchar(5);",
            "ALTER TABLE users ADD COLUMN created_at timestamptz DEFAULT clock_timestamp();",
            "ALTER TABLE users ADD COLUMN generated integer GENERATED ALWAYS AS (i * 2) STORED;",
        ] {
            let findings = second(sql);
            assert_eq!(
                only(&findings, Rule::AlterTableRewrite).len(),
                1,
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn alter_table_rewrite_ignores_no_rewrite_changes() {
        for sql in [
            "ALTER TABLE users ALTER COLUMN v TYPE varchar(20);",
            "ALTER TABLE users ALTER COLUMN v TYPE varchar;",
            "ALTER TABLE users ALTER COLUMN v TYPE text;",
            // A USING that is just the same column, under a
            // binary-coercible type change, computes nothing.
            "ALTER TABLE users ALTER COLUMN v TYPE text USING v;",
            "ALTER TABLE users ALTER COLUMN v TYPE varchar(20) USING v::varchar(20);",
            "ALTER TABLE users ALTER COLUMN v TYPE varchar(10) USING v::varchar(10);",
            "ALTER TABLE users ALTER COLUMN b TYPE varbit(20);",
            "ALTER TABLE users ALTER COLUMN n TYPE numeric(12,2);",
            "ALTER TABLE users ALTER COLUMN txt TYPE varchar;",
            "ALTER TABLE users ADD COLUMN counter integer DEFAULT 0;",
            "ALTER TABLE users ADD COLUMN seen_at timestamptz DEFAULT now();",
        ] {
            let findings = second(sql);
            assert!(
                only(&findings, Rule::AlterTableRewrite).is_empty(),
                "{sql}: {findings:?}"
            );
        }
        // A narrower numeric precision does rewrite.
        let findings = second("ALTER TABLE users ALTER COLUMN n TYPE numeric(8,2);");
        assert_eq!(only(&findings, Rule::AlterTableRewrite).len(), 1);
    }

    #[test]
    fn alter_table_rewrite_ignores_an_add_column_if_not_exists_that_added_nothing() {
        let findings = migrations(
            &[
                (
                    "001_base.sql",
                    "CREATE TABLE existing_columns (n integer);",
                    MigrationLint::All,
                ),
                (
                    "002_change.sql",
                    "ALTER TABLE existing_columns ADD COLUMN IF NOT EXISTS n integer \
                     DEFAULT random()::integer;",
                    MigrationLint::All,
                ),
            ],
            true,
        );
        assert!(
            only(&findings, Rule::AlterTableRewrite).is_empty(),
            "{findings:?}"
        );

        // A column actually added by the statement still evaluates the
        // volatile default on every row.
        let findings = migrations(
            &[
                (
                    "001_base.sql",
                    "CREATE TABLE existing_columns (n integer);",
                    MigrationLint::All,
                ),
                (
                    "002_change.sql",
                    "ALTER TABLE existing_columns ADD COLUMN IF NOT EXISTS m integer \
                     DEFAULT random()::integer;",
                    MigrationLint::All,
                ),
            ],
            true,
        );
        assert_eq!(only(&findings, Rule::AlterTableRewrite).len(), 1);
    }

    #[test]
    fn fk_without_index_matches_leading_index_columns_as_a_set() {
        let no_index = second(
            "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) REFERENCES users (id);",
        );
        assert_eq!(only(&no_index, Rule::FkWithoutIndex).len(), 1);
        assert_eq!(
            only(&no_index, Rule::FkWithoutIndex)[0].finding.message,
            "foreign key posts_author_fk on public.posts (author_id) has no index"
        );
        assert_eq!(
            only(&no_index, Rule::FkWithoutIndex)[0]
                .finding
                .help
                .as_deref(),
            Some("CREATE INDEX ON public.posts (author_id)")
        );
        for index in [
            "CREATE INDEX pairs_ab_idx ON pairs (a, b);",
            "CREATE INDEX pairs_ba_idx ON pairs (b, a);",
            "CREATE INDEX pairs_abc_idx ON pairs (a, b, c);",
        ] {
            let findings = second(&format!(
                "ALTER TABLE pairs ADD CONSTRAINT pairs_fk FOREIGN KEY (a, b) REFERENCES parents (a, b);
                 {index}"
            ));
            assert!(
                only(&findings, Rule::FkWithoutIndex).is_empty(),
                "{index}: {findings:?}"
            );
        }
        // A single-column key with a trailing column counts; one where the
        // key is only a trailing column does not.
        let trailing = second(
            "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) REFERENCES users (id);
             CREATE INDEX posts_author_id_idx ON posts (author_id, id);",
        );
        assert!(
            only(&trailing, Rule::FkWithoutIndex).is_empty(),
            "{trailing:?}"
        );
        let not_leading = second(
            "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) REFERENCES users (id);
             CREATE INDEX posts_id_author_idx ON posts (id, author_id);",
        );
        assert_eq!(only(&not_leading, Rule::FkWithoutIndex).len(), 1);

        // A partial index or an expression in a leading key position
        // doesn't count.
        for index in [
            "CREATE INDEX pairs_ab_partial ON pairs (a, b) WHERE a > 0;",
            "CREATE INDEX pairs_expr ON pairs ((a + 0), b);",
        ] {
            let findings = second(&format!(
                "ALTER TABLE pairs ADD CONSTRAINT pairs_fk FOREIGN KEY (a, b) REFERENCES parents (a, b);
                 {index}"
            ));
            assert_eq!(
                only(&findings, Rule::FkWithoutIndex).len(),
                1,
                "{index}: {findings:?}"
            );
        }
        // An expression after the leading key columns runs after the
        // equality lookup found the rows: it still serves the foreign key.
        for index in [
            "CREATE INDEX posts_lookup ON posts (author_id, lower(title));",
            "CREATE INDEX pairs_lookup ON pairs (a, b, (c + 1));",
        ] {
            let (key, table) = if index.contains("pairs") {
                (
                    "ALTER TABLE pairs ADD CONSTRAINT pairs_fk FOREIGN KEY (a, b) REFERENCES parents (a, b);",
                    "pairs",
                )
            } else {
                (
                    "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) REFERENCES users (id);",
                    "posts",
                )
            };
            let findings = second(&format!("{key}\n{index}"));
            assert!(
                only(&findings, Rule::FkWithoutIndex).is_empty(),
                "{table} {index}: {findings:?}"
            );
        }
    }

    #[test]
    fn fk_without_index_accepts_an_index_on_columns_finding_one_parent() {
        // A composite key whose leading index column references a unique
        // column alone: every row matching it references one parent, so the
        // index finds exactly the rows the whole key does.
        const TENANTS: &str = "CREATE TABLE exercises (
                 id integer PRIMARY KEY,
                 tenant_id integer NOT NULL,
                 code integer NOT NULL,
                 UNIQUE (id, tenant_id),
                 UNIQUE (code, tenant_id)
             );
             CREATE TABLE scopes (
                 id integer PRIMARY KEY,
                 exercise_id integer NOT NULL,
                 exercise_code integer,
                 tenant_id integer NOT NULL,
                 other integer
             );";
        for (sql, reported) in [
            // `exercises.id` is unique alone: served.
            (
                "ALTER TABLE scopes ADD FOREIGN KEY (exercise_id, tenant_id)
                     REFERENCES exercises (id, tenant_id);
                 CREATE INDEX ON scopes (exercise_id);",
                false,
            ),
            (
                "ALTER TABLE scopes ADD FOREIGN KEY (tenant_id, exercise_id)
                     REFERENCES exercises (tenant_id, id);
                 CREATE UNIQUE INDEX ON scopes (exercise_id, other);",
                false,
            ),
            (
                "ALTER TABLE scopes ADD FOREIGN KEY (exercise_id, tenant_id)
                     REFERENCES exercises (id, tenant_id);
                 CREATE INDEX ON scopes USING hash (exercise_id);",
                false,
            ),
            // `tenant_id` alone references nothing unique.
            (
                "ALTER TABLE scopes ADD FOREIGN KEY (exercise_id, tenant_id)
                     REFERENCES exercises (id, tenant_id);
                 CREATE INDEX ON scopes (tenant_id, other);",
                true,
            ),
            // `exercises.code` is unique only with the tenant.
            (
                "ALTER TABLE scopes ADD FOREIGN KEY (exercise_code, tenant_id)
                     REFERENCES exercises (code, tenant_id);
                 CREATE INDEX ON scopes (exercise_code);",
                true,
            ),
            // The key column is not leading.
            (
                "ALTER TABLE scopes ADD FOREIGN KEY (exercise_id, tenant_id)
                     REFERENCES exercises (id, tenant_id);
                 CREATE INDEX ON scopes (other, exercise_id);",
                true,
            ),
        ] {
            let findings = migrations(
                &[
                    ("001_base.sql", TENANTS, MigrationLint::All),
                    ("002_change.sql", sql, MigrationLint::All),
                ],
                true,
            );
            assert_eq!(
                only(&findings, Rule::FkWithoutIndex).len(),
                usize::from(reported),
                "{sql}: {findings:?}"
            );
        }
        // A partial unique index on the parent doesn't make the column
        // unique.
        let findings = migrations(
            &[
                (
                    "001_base.sql",
                    "CREATE TABLE exercises (id integer, tenant_id integer, UNIQUE (id, tenant_id));
                     CREATE UNIQUE INDEX ON exercises (id) WHERE id > 0;
                     CREATE TABLE scopes (exercise_id integer, tenant_id integer);",
                    MigrationLint::All,
                ),
                (
                    "002_change.sql",
                    "ALTER TABLE scopes ADD FOREIGN KEY (exercise_id, tenant_id)
                         REFERENCES exercises (id, tenant_id);
                     CREATE INDEX ON scopes (exercise_id);",
                    MigrationLint::All,
                ),
            ],
            true,
        );
        assert_eq!(
            only(&findings, Rule::FkWithoutIndex).len(),
            1,
            "{findings:?}"
        );
    }

    #[test]
    fn fk_without_index_accepts_not_null_partial_indexes() {
        // A partial index whose predicate only requires the referencing
        // columns to be NOT NULL serves the foreign-key check: its equality
        // lookup implies exactly that.
        for index in [
            "CREATE INDEX posts_author_partial ON posts (author_id) WHERE author_id IS NOT NULL;",
            "CREATE INDEX posts_author_partial ON posts (author_id) WHERE (author_id) IS NOT NULL;",
        ] {
            let findings = second(&format!(
                "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) REFERENCES users (id);
                 {index}"
            ));
            assert!(
                only(&findings, Rule::FkWithoutIndex).is_empty(),
                "{index}: {findings:?}"
            );
        }
        // A composite key's predicate can test each column, with nested ANDs
        // and parentheses.
        for index in [
            "CREATE INDEX pairs_ab_partial ON pairs (a, b) WHERE a IS NOT NULL AND b IS NOT NULL;",
            "CREATE INDEX pairs_ab_partial ON pairs (a, b) WHERE (a IS NOT NULL AND (b IS NOT NULL));",
            "CREATE INDEX pairs_ab_partial ON pairs (a, b) WHERE pairs.a IS NOT NULL AND pairs.b IS NOT NULL;",
        ] {
            let findings = second(&format!(
                "ALTER TABLE pairs ADD CONSTRAINT pairs_fk FOREIGN KEY (a, b) REFERENCES parents (a, b);
                 {index}"
            ));
            assert!(
                only(&findings, Rule::FkWithoutIndex).is_empty(),
                "{index}: {findings:?}"
            );
        }
        // Anything else does not count.
        for index in [
            "CREATE INDEX posts_author_partial ON posts (author_id) WHERE id IS NOT NULL;",
            "CREATE INDEX posts_author_partial ON posts (author_id) WHERE author_id IS NULL;",
            "CREATE INDEX posts_author_partial ON posts (author_id) WHERE title = 'x';",
            "CREATE INDEX posts_author_partial ON posts (author_id) WHERE author_id = 1;",
            "CREATE INDEX posts_author_partial ON posts (author_id) WHERE NOT author_id IS NULL;",
            "CREATE INDEX pairs_ab_partial ON pairs (a, b) WHERE a IS NOT NULL OR b IS NOT NULL;",
            "CREATE INDEX pairs_ab_partial ON pairs (a, b) WHERE (a, b) IS NOT NULL;",
        ] {
            let (table, key) = if index.contains("pairs") {
                (
                    "pairs",
                    "ALTER TABLE pairs ADD CONSTRAINT pairs_fk FOREIGN KEY (a, b) REFERENCES parents (a, b);",
                )
            } else {
                (
                    "posts",
                    "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) REFERENCES users (id);",
                )
            };
            let findings = second(&format!("{key}\n{index}"));
            assert_eq!(
                only(&findings, Rule::FkWithoutIndex).len(),
                1,
                "{table} {index}: {findings:?}"
            );
        }
    }

    #[test]
    fn redundant_index_prefix_exact_and_unique_cases() {
        let prefix = second(
            "CREATE INDEX idx_users_email ON users (email);
             CREATE INDEX idx_users_email_name ON users (email, name);",
        );
        assert_eq!(only(&prefix, Rule::RedundantIndex).len(), 1);
        assert_eq!(
            only(&prefix, Rule::RedundantIndex)[0].finding.message,
            "index idx_users_email is redundant with idx_users_email_name"
        );
        assert_eq!(
            only(&prefix, Rule::RedundantIndex)[0].finding.severity,
            Severity::Warning
        );

        let exact = second(
            "CREATE INDEX idx_users_email ON users (email);
             CREATE INDEX idx_users_email_two ON users (email);",
        );
        assert_eq!(only(&exact, Rule::RedundantIndex).len(), 1);
        assert_eq!(
            only(&exact, Rule::RedundantIndex)[0].finding.message,
            "index idx_users_email_two is redundant with idx_users_email"
        );

        let unique = second(
            "CREATE UNIQUE INDEX idx_users_email ON users (email);
             CREATE UNIQUE INDEX idx_users_email_two ON users (email);",
        );
        assert_eq!(only(&unique, Rule::RedundantIndex).len(), 1);
        assert_eq!(
            only(&unique, Rule::RedundantIndex)[0].finding.message,
            "index idx_users_email_two is redundant with idx_users_email"
        );
        // A non-unique index is covered by a broader unique one; a unique
        // index is not covered by a non-unique exact one.
        let unique_prefix = second(
            "CREATE INDEX idx_users_email ON users (email);
             CREATE UNIQUE INDEX idx_users_email_name ON users (email, name);",
        );
        assert_eq!(only(&unique_prefix, Rule::RedundantIndex).len(), 1);
        let unique_not_covered = second(
            "CREATE INDEX idx_users_email_name ON users (email, name);
             CREATE UNIQUE INDEX idx_users_email_unique ON users (email);",
        );
        assert!(only(&unique_not_covered, Rule::RedundantIndex).is_empty());

        // A different operator class makes the indexes different.
        let opclass = second(
            "CREATE INDEX idx_users_txt ON users (txt);
             CREATE INDEX idx_users_txt_pattern ON users (txt text_pattern_ops);",
        );
        assert!(only(&opclass, Rule::RedundantIndex).is_empty());

        // An index backing a constraint is only reported as an exact
        // duplicate; a plain index with its columns is still redundant.
        let constraint = second("CREATE INDEX constrained_id_idx ON constrained (id);");
        assert_eq!(only(&constraint, Rule::RedundantIndex).len(), 1);
        assert_eq!(
            only(&constraint, Rule::RedundantIndex)[0].finding.message,
            "index constrained_id_idx is redundant with constrained_pkey"
        );
    }

    #[test]
    fn redundant_index_respects_include_columns_and_sort_order() {
        // A covering index serves index-only scans the plain one can't: it
        // is not redundant, while the plain one is.
        let covering = second(
            "CREATE INDEX idx_users_email ON users (email);
             CREATE INDEX idx_users_email_cover ON users (email) INCLUDE (name);",
        );
        let found = only(&covering, Rule::RedundantIndex);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].finding.message,
            "index idx_users_email is redundant with idx_users_email_cover"
        );
        let two_covering = second(
            "CREATE INDEX idx_a ON users (email) INCLUDE (name);
             CREATE INDEX idx_b ON users (email) INCLUDE (txt);",
        );
        assert!(only(&two_covering, Rule::RedundantIndex).is_empty());

        // A different order serves different ORDER BYs.
        for sql in [
            "CREATE INDEX idx_a ON users (email, name);
             CREATE INDEX idx_b ON users (email, name DESC);",
            "CREATE INDEX idx_a ON users (email);
             CREATE INDEX idx_b ON users (email NULLS FIRST, name);",
        ] {
            assert!(only(&second(sql), Rule::RedundantIndex).is_empty(), "{sql}");
        }
        // The defaults spelled out are the same order.
        let spelled = second(
            "CREATE INDEX idx_a ON users (email DESC NULLS FIRST);
             CREATE INDEX idx_b ON users (email DESC, name);",
        );
        assert_eq!(only(&spelled, Rule::RedundantIndex).len(), 1);
    }

    #[test]
    fn redundant_index_keeps_nulls_not_distinct_and_deferrability_apart() {
        // A NULLS NOT DISTINCT unique index rejects duplicate NULLs, which
        // the NULLS DISTINCT one allows: only the loose one is redundant.
        let findings = second(
            "CREATE TABLE codes (code text);
             CREATE UNIQUE INDEX codes_loose ON codes (code);
             CREATE UNIQUE INDEX codes_strict ON codes (code) NULLS NOT DISTINCT;",
        );
        let found = only(&findings, Rule::RedundantIndex);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            found[0].finding.message,
            "index codes_loose is redundant with codes_strict"
        );

        // A deferrable unique constraint checks at commit, an immediate
        // unique index at each statement: neither replaces the other.
        let findings = second(
            "CREATE TABLE deferred_codes (code text);
             ALTER TABLE deferred_codes ADD CONSTRAINT deferred_codes_key
                 UNIQUE (code) DEFERRABLE INITIALLY DEFERRED;
             CREATE UNIQUE INDEX immediate_unique ON deferred_codes (code);",
        );
        assert!(
            only(&findings, Rule::RedundantIndex).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn redundant_index_never_names_a_constraint_backed_index() {
        // The constraint's index cannot be dropped with DROP INDEX, and ON
        // CONFLICT ON CONSTRAINT depends on it: report the standalone
        // duplicate instead, even though it was created first.
        let findings = second(
            "CREATE TABLE named_keys (id integer);
             CREATE UNIQUE INDEX standalone_unique ON named_keys (id);
             ALTER TABLE named_keys ADD CONSTRAINT named_unique UNIQUE (id);",
        );
        let found = only(&findings, Rule::RedundantIndex);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            found[0].finding.message,
            "index standalone_unique is redundant with named_unique"
        );
    }

    #[test]
    fn set_not_null_scan_ignores_a_column_already_not_null() {
        let findings = second("ALTER TABLE users ALTER COLUMN name SET NOT NULL;");
        assert!(
            only(&findings, Rule::SetNotNullScan).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn set_not_null_scan_checks_every_child() {
        let base = "CREATE TABLE parent (x integer, CHECK (x IS NOT NULL) NO INHERIT);
                    CREATE TABLE child () INHERITS (parent);
                    CREATE TABLE p (x integer) PARTITION BY LIST (x);
                    CREATE TABLE p1 PARTITION OF p (CHECK (x IS NOT NULL)) FOR VALUES IN (1);
                    CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2);
                    ALTER TABLE p2 ADD CONSTRAINT p2_x CHECK (x IS NOT NULL);";
        // The NO INHERIT check proves the parent, not its child, which
        // PostgreSQL scans; with ONLY the child is left alone. Each
        // partition's own check proves it, and the partitioned table has
        // no rows.
        for (sql, reported) in [
            ("ALTER TABLE parent ALTER COLUMN x SET NOT NULL;", true),
            (
                "ALTER TABLE ONLY parent ALTER COLUMN x SET NOT NULL;",
                false,
            ),
            ("ALTER TABLE p ALTER COLUMN x SET NOT NULL;", false),
        ] {
            let findings = migrations(
                &[
                    ("001_base.sql", base, MigrationLint::All),
                    ("002_change.sql", sql, MigrationLint::All),
                ],
                true,
            );
            assert_eq!(
                only(&findings, Rule::SetNotNullScan).len(),
                usize::from(reported),
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn fk_without_index_needs_an_index_that_serves_equality() {
        for (index, indexed) in [
            ("CREATE INDEX ON posts USING hash (author_id);", true),
            ("CREATE INDEX ON posts USING brin (author_id);", false),
        ] {
            let findings = second(&format!(
                "{index}
                 ALTER TABLE posts ADD CONSTRAINT posts_author_fk
                     FOREIGN KEY (author_id) REFERENCES users (id) NOT VALID;"
            ));
            assert_eq!(
                only(&findings, Rule::FkWithoutIndex).is_empty(),
                indexed,
                "{index}: {findings:?}"
            );
        }
    }

    #[test]
    fn adding_an_index_backed_constraint_blocks_writes() {
        for sql in [
            "ALTER TABLE posts ADD CONSTRAINT posts_title_key UNIQUE (title);",
            "ALTER TABLE comments ADD COLUMN slug text UNIQUE;",
            "ALTER TABLE pairs ADD CONSTRAINT pairs_ab_key UNIQUE (a, b);",
        ] {
            let found = only(&second(sql), Rule::CreateIndexBlocking);
            assert_eq!(found.len(), 1, "{sql}: {found:?}");
            assert!(
                found[0]
                    .finding
                    .message
                    .starts_with("adding the constraint builds its index"),
                "{found:?}"
            );
        }
        // Adopting an index built concurrently builds nothing.
        let findings = migrations(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_index.sql",
                    "-- no-transaction\nCREATE UNIQUE INDEX CONCURRENTLY posts_title_key ON posts (title);",
                    MigrationLint::All,
                ),
                (
                    "003_constraint.sql",
                    "ALTER TABLE posts ADD CONSTRAINT posts_title_key UNIQUE USING INDEX posts_title_key;",
                    MigrationLint::All,
                ),
            ],
            true,
        );
        assert!(
            only(&findings, Rule::CreateIndexBlocking).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn migration_allow_comments_suppress_per_statement() {
        for comment in [
            "-- typedpg-lint: allow(create_index_blocking)",
            "/* typedpg-lint: allow(create_index_blocking) */",
        ] {
            let findings = second(&format!(
                "{comment}\nCREATE INDEX users_email_idx ON users (email);"
            ));
            assert!(
                only(&findings, Rule::CreateIndexBlocking).is_empty(),
                "{comment}"
            );
        }
        // The comment applies to the statement it leads into, not the next.
        let text = "-- typedpg-lint: allow(create_index_blocking)\nCREATE INDEX users_name_idx ON users (name);\n\
                    CREATE INDEX users_email_idx ON users (email);";
        let findings = second(text);
        let blocking = only(&findings, Rule::CreateIndexBlocking);
        assert_eq!(blocking.len(), 1, "{findings:?}");
        assert_eq!(
            &text[blocking[0].finding.span.clone()],
            "CREATE INDEX users_email_idx ON users (email)"
        );
    }

    #[test]
    fn a_comment_after_a_migration_statement_on_its_line_is_its_own() {
        // After the `;`, on the statement's last line: the statement's, not
        // the next one's.
        let text = "CREATE INDEX users_name_idx ON users (name); \
                    -- typedpg-lint: allow(create_index_blocking)\n\
                    CREATE INDEX users_email_idx ON users (email);";
        let findings = second(text);
        let blocking = only(&findings, Rule::CreateIndexBlocking);
        assert_eq!(blocking.len(), 1, "{findings:?}");
        assert_eq!(
            &text[blocking[0].finding.span.clone()],
            "CREATE INDEX users_email_idx ON users (email)"
        );
        // On the file's last statement too, and an invalid one there is
        // reported once.
        let text = "CREATE INDEX users_email_idx ON users (email); \
                    /* typedpg-lint: allow(create_index_blocking) */";
        assert!(only(&second(text), Rule::CreateIndexBlocking).is_empty());
        let text = "CREATE INDEX users_email_idx ON users (email); \
                    -- typedpg-lint: allow(no_such_rule)\n";
        let findings = second(text);
        assert_eq!(only(&findings, Rule::InvalidAllow).len(), 1, "{findings:?}");
        assert_eq!(only(&findings, Rule::CreateIndexBlocking).len(), 1);
        // A comment on the next line leads into the next statement.
        let text = "CREATE INDEX users_name_idx ON users (name);\n\
                    -- typedpg-lint: allow(create_index_blocking)\n\
                    CREATE INDEX users_email_idx ON users (email);";
        let findings = second(text);
        let blocking = only(&findings, Rule::CreateIndexBlocking);
        assert_eq!(blocking.len(), 1, "{findings:?}");
        assert_eq!(
            &text[blocking[0].finding.span.clone()],
            "CREATE INDEX users_name_idx ON users (name)"
        );
    }

    #[test]
    fn trailing_comments_end_at_the_statements_line() {
        fn end_of(sql: &str) -> &str {
            let end = sql.find(" ;").or_else(|| sql.find(';')).unwrap_or(8);
            &sql[trailing_comments_end(sql, end)..]
        }
        assert_eq!(end_of("SELECT 1; -- a\nSELECT 2"), "\nSELECT 2");
        assert_eq!(end_of("SELECT 1 ; /* a */ /* b */\nx"), "\nx");
        assert_eq!(end_of("SELECT 1 -- a\nx"), "\nx");
        assert_eq!(end_of("SELECT 1; /* a /* nested */ */ -- b\rx"), "\rx");
        // Nothing trails: the statement's end.
        assert_eq!(end_of("SELECT 1;\n-- a"), ";\n-- a");
        assert_eq!(end_of("SELECT 1; SELECT 2; -- a"), "; SELECT 2; -- a");
    }

    #[test]
    fn migration_allow_comments_are_validated() {
        let findings = second(
            "-- typedpg-lint: allow(no_such_rule)\nCREATE INDEX users_email_idx ON users (email);",
        );
        let invalid = only(&findings, Rule::InvalidAllow);
        assert_eq!(invalid.len(), 1, "{findings:?}");
        assert_eq!(invalid[0].finding.severity, Severity::Error);
        assert!(invalid[0].finding.message.contains("unknown lint rule"));
        assert_eq!(only(&findings, Rule::CreateIndexBlocking).len(), 1);

        let findings = second(
            "-- typedpg-lint: alow(create_index_blocking)\nCREATE INDEX users_email_idx ON users (email);",
        );
        let invalid = only(&findings, Rule::InvalidAllow);
        assert_eq!(invalid.len(), 1, "{findings:?}");
        assert!(
            invalid[0]
                .finding
                .message
                .starts_with("malformed typedpg-lint comment")
        );
    }

    #[test]
    fn none_files_report_nothing() {
        let findings = migrations(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_extra.sql",
                    "-- typedpg-lint: allow(no_such_rule)
                     CREATE INDEX posts_author_idx ON posts (author_id);
                     ALTER TABLE posts ADD CONSTRAINT posts_author_fk
                         FOREIGN KEY (author_id) REFERENCES users (id);",
                    MigrationLint::None,
                ),
            ],
            true,
        );
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn schema_only_files_skip_statement_rules_and_report_schema_rules() {
        let findings = migrations(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_unchanged.sql",
                    "CREATE TABLE books (
                         id integer PRIMARY KEY,
                         author_id integer REFERENCES users (id)
                     );
                     CREATE INDEX users_email_idx ON users (email);",
                    MigrationLint::SchemaOnly,
                ),
            ],
            true,
        );
        assert!(
            only(&findings, Rule::CreateIndexBlocking).is_empty(),
            "{findings:?}"
        );
        let fk = only(&findings, Rule::FkWithoutIndex);
        assert_eq!(fk.len(), 1, "{findings:?}");
        assert_eq!(fk[0].file, 1);
        assert_eq!(
            fk[0].finding.help.as_deref(),
            Some(
                "CREATE INDEX CONCURRENTLY ON public.books (author_id), in a new migration whose \
                 first line is -- no-transaction"
            )
        );
    }

    #[test]
    fn schema_only_redundant_indexes_point_at_a_new_migration() {
        let findings = migrations(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_unchanged.sql",
                    "CREATE INDEX users_email_idx ON users (email);
                     CREATE INDEX users_email_idx_two ON users (email);",
                    MigrationLint::SchemaOnly,
                ),
            ],
            true,
        );
        let redundant = only(&findings, Rule::RedundantIndex);
        assert_eq!(redundant.len(), 1, "{findings:?}");
        assert_eq!(redundant[0].file, 1);
        assert_eq!(
            redundant[0].finding.help.as_deref(),
            Some(
                "DROP INDEX CONCURRENTLY users_email_idx_two, in a new migration whose first line \
                 is -- no-transaction"
            )
        );
    }

    #[test]
    fn schema_only_files_honor_allow_comments() {
        let findings = migrations(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_unchanged.sql",
                    "-- typedpg-lint: allow(fk_without_index)
                     CREATE TABLE books (
                         id integer PRIMARY KEY,
                         author_id integer REFERENCES users (id)
                     );
                     -- typedpg-lint: allow(create_index_blocking)
                     CREATE INDEX users_email_idx ON users (email);",
                    MigrationLint::SchemaOnly,
                ),
            ],
            true,
        );
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn schema_only_files_still_validate_allow_comments() {
        let findings = migrations(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_unchanged.sql",
                    "-- typedpg-lint: allow(no_such_rule)
                     CREATE INDEX users_email_idx ON users (email);",
                    MigrationLint::SchemaOnly,
                ),
            ],
            true,
        );
        let invalid = only(&findings, Rule::InvalidAllow);
        assert_eq!(invalid.len(), 1, "{findings:?}");
        assert_eq!(invalid[0].file, 1);
        assert!(invalid[0].finding.message.contains("unknown lint rule"));
    }

    #[test]
    fn migration_findings_are_trimmed_statements_in_their_file() {
        // This test pins `create_index_blocking`'s span; the newer
        // `lock_without_timeout` also reports a non-concurrent CREATE INDEX,
        // so keep it out of this count.
        let text = "-- typedpg-lint: allow(lock_without_timeout)\n  CREATE INDEX users_email_idx ON users (email);  ";
        let findings = second(text);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(
            &text[findings[0].finding.span.clone()],
            "CREATE INDEX users_email_idx ON users (email)"
        );
    }

    #[test]
    fn migration_rule_names_and_defaults() {
        assert_rule_lists_match();
        for (rule, severity) in [
            (Rule::NotInNullable, Severity::Error),
            (Rule::CreateIndexBlocking, Severity::Warning),
            (Rule::AddConstraintScan, Severity::Warning),
            (Rule::SetNotNullScan, Severity::Warning),
            (Rule::AlterTableRewrite, Severity::Warning),
            (Rule::FkWithoutIndex, Severity::Warning),
            (Rule::RedundantIndex, Severity::Warning),
            (Rule::DropIndexBlocking, Severity::Warning),
            (Rule::RebuildBlocking, Severity::Warning),
            (Rule::DetachPartitionBlocking, Severity::Warning),
            (Rule::ValidateConstraintBlocking, Severity::Warning),
            (Rule::AttachPartitionScan, Severity::Warning),
            (Rule::TableWithoutPrimaryKey, Severity::Warning),
            (Rule::PolicyWithoutRls, Severity::Error),
            (Rule::RlsWithoutPolicy, Severity::Error),
            (Rule::SecurityDefinerWithoutSearchPath, Severity::Error),
        ] {
            assert_eq!(rule.default_severity(), severity, "{rule}");
        }
    }

    #[test]
    fn a_query_is_linted_as_its_roles() {
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_sql(
                "CREATE ROLE app; CREATE ROLE reporting; CREATE ROLE other;
                 CREATE SCHEMA app_data;
                 CREATE TABLE t (id integer PRIMARY KEY, name text NOT NULL);
                 CREATE TABLE app_data.t (id integer PRIMARY KEY, name text);
                 GRANT USAGE ON SCHEMA app_data TO app;
                 GRANT SELECT ON t, app_data.t TO app, reporting;
                 ALTER ROLE app SET search_path = app_data, public;",
            )
            .unwrap();
        let sql = "SELECT id FROM t WHERE name IS NOT NULL";
        let options = LintOptions::default();
        let rules_of = |sql: &str, roles: &[&str]| -> Result<Vec<Rule>, String> {
            let roles: Vec<String> = roles.iter().map(|r| (*r).to_owned()).collect();
            lint_query_called_as(&catalog, sql, &[], &roles, &options)
                .map(|findings| findings.iter().map(|f| f.finding.rule).collect())
                .map_err(|error| error.error.to_string())
        };
        let rules = |roles: &[&str]| rules_of(sql, roles);
        // `public.t.name` is NOT NULL: the plain analysis finds the check
        // redundant, and so does `reporting`'s, whose search path is the
        // default one.
        assert_eq!(rules(&[]), Ok(vec![Rule::RedundantNullCheck]));
        assert_eq!(rules(&["reporting"]), Ok(vec![Rule::RedundantNullCheck]));
        // `app`'s search path finds `app_data.t`, whose `name` may be NULL.
        assert_eq!(rules(&["app"]), Ok(vec![]));
        // A role that may not read the table fails, as the macro does.
        let error = rules(&["other"]).unwrap_err();
        assert!(
            error.starts_with("permission denied for table t"),
            "{error}"
        );
        // Roles resolving the query differently fail too.
        let error = rules_of("SELECT name FROM t", &["reporting", "app"]).unwrap_err();
        assert!(
            error.starts_with("query resolves differently for roles"),
            "{error}"
        );
    }

    /// A catalog where role `app`'s search path finds `app_data.t` before
    /// `public.t`, a table of the same name with other columns.
    fn shadowing_role_catalog() -> PgCatalog {
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_sql(
                "CREATE ROLE app;
                 CREATE SCHEMA app_data;
                 CREATE TABLE t (id integer PRIMARY KEY, name text NOT NULL);
                 CREATE TABLE app_data.t (x bigint PRIMARY KEY, y text);
                 GRANT USAGE ON SCHEMA app_data TO app;
                 GRANT SELECT, INSERT ON t, app_data.t TO app;
                 ALTER ROLE app SET search_path = app_data, public;",
            )
            .unwrap();
        catalog
    }

    #[test]
    fn a_fix_is_verified_as_the_role() {
        let catalog = shadowing_role_catalog();
        let options = LintOptions::default();
        let sql = "SELECT x::bigint FROM t";
        // As `app`, `t` is `app_data.t`, whose `x` is already bigint: the
        // cast is redundant, and dropping it keeps the column's type — as
        // `app` analyzes the fixed query. The plain analysis of
        // `SELECT x FROM t` (`public.t`, without `x`) fails, so a check
        // made without the role withholds the fix (and panics in a test).
        let findings =
            lint_query_called_as(&catalog, sql, &[], &["app".to_owned()], &options).unwrap();
        let rules: Vec<Rule> = findings.iter().map(|f| f.finding.rule).collect();
        assert_eq!(rules, vec![Rule::RedundantCast]);
        let fixed = apply_edits(sql, &findings[0].finding.fix).unwrap();
        assert_eq!(fixed, "SELECT x FROM t");
        // `public.t` has no `x`: the plain analysis rejects the query.
        assert!(lint_query_called_as(&catalog, sql, &[], &[], &options).is_err());
        // The check runs as the role: a fix only the schema owner's search
        // path keeps the shape of is refused.
        let original = catalog.analyze_as(sql, "app").unwrap();
        let fix = findings[0].finding.fix.clone();
        assert!(
            fix_keeps_shape(
                &catalog,
                &["app".to_owned()],
                sql,
                &original,
                &fix,
                ExpectedColumns::Same
            )
            .is_ok()
        );
        assert!(
            fix_keeps_shape(&catalog, &[], sql, &original, &fix, ExpectedColumns::Same).is_err()
        );
    }

    #[test]
    fn a_rules_catalog_lookups_see_the_roles_table() {
        let catalog = shadowing_role_catalog();
        let options = LintOptions::default();
        // `insert_without_columns` looks up the table's columns itself to
        // build its fix: as `app`, they are `app_data.t`'s.
        let sql = "INSERT INTO t VALUES (1, 'a')";
        let fix_of = |roles: &[String]| -> String {
            let findings = lint_query_called_as(&catalog, sql, &[], roles, &options).unwrap();
            let finding = findings
                .iter()
                .find(|f| f.finding.rule == Rule::InsertWithoutColumns)
                .expect("an insert_without_columns finding");
            apply_edits(sql, &finding.finding.fix).unwrap()
        };
        assert_eq!(
            fix_of(&["app".to_owned()]),
            "INSERT INTO t (x, y) VALUES (1, 'a')"
        );
        assert_eq!(fix_of(&[]), "INSERT INTO t (id, name) VALUES (1, 'a')");
    }

    /// What each table reference named `name` of `view`'s tree resolved
    /// to, in the order they are written.
    fn relations_named(
        view: &typedpg_analyzer::QueryView,
        name: &str,
    ) -> Vec<Option<typedpg_analyzer::RelationRef>> {
        let mut refs: Vec<(i32, Option<typedpg_analyzer::RelationRef>)> = view
            .tree
            .nodes()
            .filter_map(|(node, _)| match node {
                typedpg_pg_query::NodeRef::RangeVar(rv) if rv.relname == name => {
                    Some((rv.location, view.relation_of(rv)))
                }
                _ => None,
            })
            .collect();
        refs.sort_by_key(|(location, _)| *location);
        refs.dedup_by_key(|(location, _)| *location);
        refs.into_iter().map(|(_, target)| target).collect()
    }

    fn relid(catalog: &PgCatalog, schema: &str, name: &str) -> typedpg_analyzer::RelationRef {
        typedpg_analyzer::RelationRef::Relation(
            catalog.resolve_table(Some(schema), name).unwrap().oid,
        )
    }

    #[test]
    fn a_table_reference_resolves_as_the_analyzer_resolved_it() {
        use typedpg_analyzer::RelationRef;
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_sql(
                "CREATE TABLE t (id integer PRIMARY KEY, email text);
                 CREATE INDEX ON t (email);",
            )
            .unwrap();
        let t = relid(&catalog, "public", "t");
        // A `WITH` query hides the table in the statement it belongs to,
        // but not in its own body, a schema-qualified reference, or a
        // data-modifying statement's target.
        let view = catalog
            .query_view(
                "WITH t AS (SELECT id FROM t) \
                 SELECT * FROM t JOIN public.t p USING (id) \
                 WHERE id IN (SELECT id FROM t)",
            )
            .unwrap();
        assert_eq!(
            relations_named(&view, "t"),
            vec![
                Some(t),
                Some(RelationRef::Cte),
                Some(t),
                Some(RelationRef::Cte)
            ]
        );
        let view = catalog
            .query_view("WITH t AS (SELECT 1) UPDATE t SET email = 'a' WHERE id = 1")
            .unwrap();
        assert_eq!(relations_named(&view, "t"), vec![Some(t)]);
        // The rules read it: the UPDATE's target is the table, whose index
        // on `email` `lower(email)` can't use.
        let findings = lint(
            &catalog,
            "WITH t AS (SELECT 1) UPDATE t SET email = 'a' WHERE lower(email) = $1",
        );
        assert!(
            findings
                .iter()
                .any(|f| f.rule == Rule::NonSargablePredicate),
            "{findings:?}"
        );
    }

    #[test]
    fn a_table_reference_resolves_along_the_roles_search_path() {
        let catalog = shadowing_role_catalog();
        let sql = "SELECT * FROM t";
        let plain = catalog.query_view(sql).unwrap();
        assert_eq!(
            relations_named(&plain, "t"),
            vec![Some(relid(&catalog, "public", "t"))]
        );
        let scoped = catalog.with_role_search_path("app");
        let as_app = scoped.query_view(sql).unwrap();
        assert_eq!(
            relations_named(&as_app, "t"),
            vec![Some(relid(&catalog, "app_data", "t"))]
        );
    }

    #[test]
    fn a_view_bodys_table_reference_does_not_pass_for_the_querys() {
        let ddl = "CREATE SCHEMA s;
                   CREATE TABLE t (id integer PRIMARY KEY);
                   CREATE TABLE s.t (id integer PRIMARY KEY);
                   SET search_path = s;
                   CREATE VIEW public.v AS SELECT * FROM t;
                   RESET search_path;";
        let mut catalog = PgCatalog::new().unwrap();
        catalog.apply_sql(ddl).unwrap();
        // The view's stored query, analyzed again as the query reads it,
        // has its `t`, a table, at an offset of the migration's text: the
        // query's own `t`, padded to the same offset, keeps what it
        // resolved to — a `WITH` query, or the table.
        let offset = ddl.find("FROM t;").unwrap() + "FROM ".len();
        let query = |prefix: &str| format!("{prefix}{}t, v", " ".repeat(offset - prefix.len()));
        let sql = query("WITH t AS (SELECT 1 AS id) SELECT t.id FROM ");
        let view = catalog.query_view(&sql).unwrap();
        assert_eq!(
            relations_named(&view, "t"),
            vec![Some(typedpg_analyzer::RelationRef::Cte)]
        );
        let sql = query("SELECT t.id FROM ");
        let view = catalog.query_view(&sql).unwrap();
        assert_eq!(
            relations_named(&view, "t"),
            vec![Some(relid(&catalog, "public", "t"))]
        );
    }
}

#[cfg(test)]
mod migration_rules {
    use super::*;

    /// Every rule the migrations' lint and `deployed_query_breakage` name
    /// is in [`MIGRATION_RULES`]: a rule missing there would let two crates
    /// that lint migrations differently share a database.
    #[test]
    fn list_every_rule_the_migration_lint_reads() {
        let sources = [include_str!("migrations.rs"), include_str!("deployed.rs")];
        for rule in Rule::ALL {
            let named = format!("Rule::{rule:?}");
            let read = sources.iter().any(|source| {
                source.match_indices(&named).any(|(at, _)| {
                    !source[at + named.len()..].starts_with(|c: char| c.is_ascii_alphanumeric())
                })
            });
            if read {
                assert!(MIGRATION_RULES.contains(&rule), "{rule:?} is missing");
            }
        }
    }
}

#[cfg(test)]
mod every_finding_has_help {
    use super::*;
    use typedpg_analyzer::PgCatalog;

    fn catalog() -> PgCatalog {
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_sql(
                "CREATE TABLE users (
                    id bigint PRIMARY KEY,
                    name text,
                    email varchar(100) NOT NULL UNIQUE,
                    code char(3),
                    created_at timestamp,
                    price double precision,
                    active boolean,
                    score integer CHECK (score >= 0)
                 );
                 CREATE TABLE posts (
                    id bigint PRIMARY KEY,
                    user_id bigint NOT NULL REFERENCES users,
                    title text NOT NULL
                 );
                 CREATE INDEX users_created_at_idx ON users (created_at);",
            )
            .unwrap();
        catalog
    }

    fn call(method: CallMethod, name: &str) -> Call {
        Call {
            method,
            name: name.to_owned(),
            language: Language::TypeScript,
            stringified: Vec::new(),
        }
    }

    /// The default-on query and call-site rules, with a query each reports.
    #[test]
    fn every_query_and_call_site_rule_has_help() {
        let db = catalog();
        let stringified = Call {
            stringified: vec![StringifiedValue::Param("doc".to_owned())],
            ..call(CallMethod::Execute, "execute")
        };
        let fetch_one = [call(CallMethod::FetchOne, "fetchOne")];
        let fetch_all = [call(CallMethod::FetchAll, "fetchAll")];
        let execute = [call(CallMethod::Execute, "execute")];
        let json = [stringified];
        let case: Vec<(&str, Rule, &[Call])> = vec![
            ("UPDATE users SET score = -1", Rule::CheckViolation, &[]),
            (
                "SELECT id FROM users WHERE name = NULL",
                Rule::NullComparison,
                &[],
            ),
            (
                "SELECT id FROM users WHERE name NOT IN (SELECT title FROM posts)",
                Rule::NotInNullable,
                &[],
            ),
            (
                "SELECT (SELECT title FROM posts) FROM users",
                Rule::ScalarSubqueryMultipleRows,
                &[],
            ),
            (
                "SELECT id FROM users WHERE name = $name",
                Rule::FetchOneMultipleRows,
                &fetch_one,
            ),
            ("SELECT id FROM users LIMIT 1", Rule::LimitWithoutOrder, &[]),
            (
                "SELECT id FROM users ORDER BY name LIMIT 1",
                Rule::UnstableOrder,
                &[],
            ),
            (
                "SELECT id FROM users WHERE name LIKE '%' || $q || '%'",
                Rule::LikeUnescapedParam,
                &[],
            ),
            (
                "SELECT id FROM users WHERE created_at > now()",
                Rule::TimestampTimezoneMix,
                &[],
            ),
            (
                "SELECT id FROM users WHERE price = 0.1",
                Rule::FloatEquality,
                &[],
            ),
            (
                "SELECT (id / 2)::numeric FROM users",
                Rule::IntegerDivision,
                &[],
            ),
            (
                "SELECT u.id FROM users u LEFT JOIN posts p ON p.user_id = u.id \
                 WHERE p.title = 'x'",
                Rule::LeftJoinNullified,
                &[],
            ),
            (
                "SELECT id FROM users WHERE EXISTS (SELECT 1 FROM posts WHERE email = 'x')",
                Rule::OuterReferenceInSubquery,
                &[],
            ),
            ("SELECT 1 FROM users, posts", Rule::CartesianJoin, &[]),
            (
                "SELECT 1 FROM users u, posts p WHERE u.id = p.user_id",
                Rule::CommaJoin,
                &[],
            ),
            (
                "SELECT id FROM users WHERE 1 = 1",
                Rule::ConstantCondition,
                &[],
            ),
            ("UPDATE users SET name = name", Rule::SelfAssignment, &[]),
            ("DELETE FROM users", Rule::UnboundedWrite, &[]),
            (
                "INSERT INTO users VALUES (1, 'a', 'a@b', 'x', NULL, NULL, NULL, NULL)",
                Rule::InsertWithoutColumns,
                &[],
            ),
            (
                "SELECT id FROM users WHERE created_at::date = $d",
                Rule::NonSargablePredicate,
                &[],
            ),
            ("SELECT name AS name FROM users", Rule::RedundantAlias, &[]),
            ("SELECT name::text FROM users", Rule::RedundantCast, &[]),
            (
                "SELECT DISTINCT id FROM users",
                Rule::RedundantDistinct,
                &[],
            ),
            (
                "SELECT id, name FROM users GROUP BY id, name",
                Rule::RedundantGroupBy,
                &[],
            ),
            (
                "SELECT p.id FROM posts p JOIN users u ON p.user_id = u.id",
                Rule::RedundantJoin,
                &[],
            ),
            (
                "SELECT id FROM users WHERE id = $id LIMIT 1",
                Rule::RedundantLimit,
                &[],
            ),
            (
                "SELECT id FROM users WHERE email IS NOT NULL",
                Rule::RedundantNullCheck,
                &[],
            ),
            (
                "SELECT id FROM users WHERE id = $id ORDER BY id",
                Rule::RedundantOrderBy,
                &[],
            ),
            (
                "WITH x AS (SELECT 1 AS n) SELECT id FROM users",
                Rule::UnusedCte,
                &[],
            ),
            (
                "UPDATE users SET name = $name RETURNING id",
                Rule::UnusedReturning,
                &execute,
            ),
            (
                "SELECT CASE WHEN true THEN 1 WHEN false THEN 2 END FROM users",
                Rule::UnreachableCaseBranch,
                &[],
            ),
            (
                "SELECT count(email) FROM users",
                Rule::RedundantCountArgument,
                &[],
            ),
            (
                "SELECT CASE WHEN name IS NULL THEN 'x' ELSE name END FROM users",
                Rule::SimplifiableCase,
                &[],
            ),
            (
                "SELECT id FROM users WHERE id = $id",
                Rule::FetchAllSingleRow,
                &fetch_all,
            ),
            (
                "SELECT CASE WHEN id > 0 THEN name END FROM users",
                Rule::CaseWithoutElse,
                &[],
            ),
            (
                "SELECT id, name FROM users ORDER BY 1",
                Rule::OrdinalReference,
                &[],
            ),
            (
                "SELECT id FROM users WHERE active = true",
                Rule::BooleanComparison,
                &[],
            ),
            (
                "UPDATE users SET name = ($doc::jsonb)->>'k' WHERE id = $id",
                Rule::JsonStringifyParam,
                &json,
            ),
        ];
        let mut seen = HashSet::new();
        for (sql, rule, calls) in &case {
            let findings = lint_query_called(&db, sql, calls, &LintOptions::default())
                .unwrap_or_else(|error| panic!("{sql}: {}", error.error));
            assert!(
                findings.iter().any(|finding| finding.finding.rule == *rule),
                "{sql} doesn't report {rule}: {findings:?}"
            );
            for finding in findings {
                assert!(
                    finding.finding.help.is_some(),
                    "{sql}: the {} finding has no help",
                    finding.finding.rule
                );
                seen.insert(finding.finding.rule);
            }
        }
        let expected = [
            Rule::CheckViolation,
            Rule::NullComparison,
            Rule::NotInNullable,
            Rule::ScalarSubqueryMultipleRows,
            Rule::FetchOneMultipleRows,
            Rule::LimitWithoutOrder,
            Rule::UnstableOrder,
            Rule::LikeUnescapedParam,
            Rule::TimestampTimezoneMix,
            Rule::FloatEquality,
            Rule::IntegerDivision,
            Rule::LeftJoinNullified,
            Rule::OuterReferenceInSubquery,
            Rule::CartesianJoin,
            Rule::CommaJoin,
            Rule::ConstantCondition,
            Rule::SelfAssignment,
            Rule::UnboundedWrite,
            Rule::InsertWithoutColumns,
            Rule::NonSargablePredicate,
            Rule::RedundantAlias,
            Rule::RedundantCast,
            Rule::RedundantDistinct,
            Rule::RedundantGroupBy,
            Rule::RedundantJoin,
            Rule::RedundantLimit,
            Rule::RedundantNullCheck,
            Rule::RedundantOrderBy,
            Rule::UnusedCte,
            Rule::UnusedReturning,
            Rule::UnreachableCaseBranch,
            Rule::RedundantCountArgument,
            Rule::SimplifiableCase,
            Rule::FetchAllSingleRow,
            Rule::CaseWithoutElse,
            Rule::OrdinalReference,
            Rule::BooleanComparison,
            Rule::JsonStringifyParam,
        ];
        for rule in expected {
            assert!(seen.contains(&rule), "{rule} is never reported");
        }
    }

    /// The `invalid_allow` findings, which no rule's own tests produce
    /// through the query pipeline, have a help line too.
    #[test]
    fn invalid_allow_findings_have_help() {
        let db = catalog();
        let findings = lint_query(
            &db,
            "-- typedpg-lint: allow create_index_blocking\nSELECT 1",
            &LintOptions::default(),
        )
        .unwrap();
        let invalid = findings
            .iter()
            .find(|finding| finding.rule == Rule::InvalidAllow)
            .expect("a malformed allow comment");
        assert!(invalid.help.is_some(), "{invalid:?}");
        let findings = lint_query(
            &db,
            "-- typedpg-lint: allow(nope)\nSELECT 1",
            &LintOptions::default(),
        )
        .unwrap();
        let invalid = findings
            .iter()
            .find(|finding| finding.rule == Rule::InvalidAllow)
            .expect("an unknown rule");
        assert!(invalid.help.is_some(), "{invalid:?}");
    }
}
