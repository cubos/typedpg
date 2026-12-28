//! The migration and schema rules: what a migration does to a table that
//! already has rows, and what the schema it leaves behind costs at runtime.
//!
//! Migration rules run on the catalog state before each statement, so a
//! table created earlier in the same file is empty and has no hazard. Schema
//! rules run once, on the catalog after every migration, and are placed at
//! the statement that created the object.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use typedpg_analyzer::{
    AttGenerated, ConType, DdlError, LintForeignKeyOptions, MigrationObserver, MigrationStatement,
    PgAttribute, PgCatalog, PgClass, PgClassOid, PgCollationOid, PgConstraint, PgConstraintOid,
    PgIndex, PgProcOid, PgTypeOid, ProKind, RelKind, TypCategory,
};
use typedpg_core::{QualifiedName, quote_identifier};
use typedpg_pg_query::ast::{
    AConstValue, AlterTableType, BoolExprType, ConstrType, DropBehavior, Node, Node as N,
    NullTestType, ObjectType, SortByDir, SortByNulls, TransactionStmtKind, VariableSetKind,
};

use crate::{
    AllowComment, Finding, LintOptions, RawFinding, Rule, Severity, allow_comment,
    trailing_comments_end,
};

/// What [`lint_migrations`] reports for a migration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationLint {
    /// Every rule runs: the statement rules, the schema rules and the
    /// file's allow comments are validated.
    All,
    /// The statement rules are skipped, but the schema rules still run over
    /// the final catalog and place their findings on the statements that
    /// created the objects — as do the file's own allow comments, which are
    /// still validated. Files unchanged from `--previous-deployment` and
    /// files matched by `lint.ignore` use this: their history cannot be
    /// changed, but the schema they leave behind is still linted.
    SchemaOnly,
    /// Nothing is reported: the file is somebody else's schema
    /// (`extra_migrations`), applied only so the catalog can be built.
    None,
}

/// One migration file given to [`lint_migrations`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationFile {
    /// The path diagnostics show.
    pub path: String,
    /// The file's text.
    pub sql: String,
    /// What the linter reports for this file.
    pub lint: MigrationLint,
}

/// A finding in a migration file: an index into the input slice and the
/// finding, whose span is a byte range in that file's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationFinding {
    pub file: usize,
    pub finding: Finding,
}

/// The findings of [`lint_migrations`], and the catalog the migrations
/// built — the schema their queries are analyzed against.
#[derive(Clone)]
pub struct LintedMigrations {
    pub findings: Vec<MigrationFinding>,
    pub catalog: PgCatalog,
}

/// Lint the migrations, applying them in order to build the schema they
/// leave behind.
///
/// `use_transaction` is the database runner's setting: it decides which
/// statements can run at all (a `CREATE INDEX CONCURRENTLY` in a wrapped
/// migration is an error, as it is at runtime).
pub fn lint_migrations(
    files: &[MigrationFile],
    use_transaction: bool,
    options: &LintOptions,
) -> Result<LintedMigrations, DdlError> {
    let mut catalog = PgCatalog::new().map_err(|error| {
        DdlError::Internal(format!("failed to load the PG catalog seed: {error}"))
    })?;
    catalog.set_migrations_use_transaction(use_transaction);
    let mut linter = MigrationLinter {
        files,
        options,
        current: 0,
        pre_existing: HashSet::new(),
        findings: Vec::new(),
        created_indexes: HashMap::new(),
        created_constraints: HashMap::new(),
        created_domain_constraints: HashMap::new(),
        column_creators: HashMap::new(),
        before_oid: 0,
        before_routines: HashSet::new(),
        before_relation: None,
        before_columns: HashSet::new(),
        orderings: HashMap::new(),
        comments: Vec::new(),
        used_comments: HashSet::new(),
        reported_comments: HashSet::new(),
        current_suppressed: HashSet::new(),
        current_span: 0..0,
        last_statement_end: 0,
        use_transaction,
        lock_timeout_set: false,
        lock_timeout_local: None,
        transaction_open: false,
        transaction_snapshot: None,
        savepoints: Vec::new(),
        lock_timeout_reported: false,
        created_relations: HashMap::new(),
        created_policies: HashMap::new(),
        rls_enablers: HashMap::new(),
        created_routines: HashMap::new(),
        not_valid_in_transaction: HashSet::new(),
        drop_parts: None,
    };
    for (file, migration) in files.iter().enumerate() {
        linter.begin_file(file, &catalog);
        catalog.apply_migration_observed(&migration.path, &migration.sql, &mut linter)?;
        linter.end_file();
    }
    linter.finish(&catalog);
    let mut findings = linter.findings;
    findings.sort_by(|a, b| {
        (
            a.file,
            a.finding.span.start,
            a.finding.span.end,
            a.finding.rule,
        )
            .cmp(&(
                b.file,
                b.finding.span.start,
                b.finding.span.end,
                b.finding.rule,
            ))
    });
    #[cfg(feature = "pg_sanity")]
    crate::migration_oracle::check(files, use_transaction, options, &findings);
    Ok(LintedMigrations { findings, catalog })
}

/// A `typedpg-lint` comment in a migration file.
struct Comment {
    start: usize,
    end: usize,
    kind: CommentKind,
}

enum CommentKind {
    Allow(Vec<String>),
    Malformed,
}

struct Creator {
    file: usize,
    span: Range<usize>,
    suppressed: HashSet<Rule>,
}

/// What a schema rule's finding is about, to find the statement that created
/// it.
enum CreatedObject {
    Constraint(PgConstraintOid),
    /// A domain's constraint, by its `pg_constraint.oid`.
    DomainConstraint(u32),
    Index(PgClassOid),
    Column(PgClassOid, i16),
    /// A table: the statement that created it.
    Relation(PgClassOid),
    /// A policy on a table: the `CREATE POLICY` that created it, else the
    /// table's creator.
    Policy(PgClassOid, String),
    /// A table's row-level security: the `ALTER TABLE … ENABLE ROW LEVEL
    /// SECURITY` that turned it on, else the table's creator.
    RowSecurity(PgClassOid),
    /// A function or procedure: the `CREATE [OR REPLACE]` that defined it.
    Routine(PgProcOid),
}

/// A schema rule's finding, before it is placed on its creator's statement.
struct SchemaFinding {
    object: CreatedObject,
    raw: RawFinding,
    /// The help when the creator is in a [`MigrationLint::SchemaOnly`] file:
    /// its statement cannot change, so the fix is a new migration.
    help_in_new_migration: Option<String>,
}

struct MigrationLinter<'a> {
    files: &'a [MigrationFile],
    options: &'a LintOptions,
    current: usize,
    /// The relations that existed before the current file began.
    pre_existing: HashSet<PgClassOid>,
    findings: Vec<MigrationFinding>,
    created_indexes: HashMap<PgClassOid, Creator>,
    created_constraints: HashMap<PgConstraintOid, Creator>,
    created_domain_constraints: HashMap<u32, Creator>,
    /// For each column of a table, the last statement that gave it its
    /// current type: `CREATE TABLE`, `ADD COLUMN` or `ALTER COLUMN TYPE`.
    column_creators: HashMap<(PgClassOid, i16), Creator>,
    /// The OID the statement that is running will hand out next: every
    /// relation, index or constraint it creates gets one at or above it
    /// (OIDs are never reused), so its OID tells whether the statement
    /// created it. A `CREATE TABLE IF NOT EXISTS` that found its table
    /// already there created nothing, so it defines no column's type.
    before_oid: u32,
    /// The migrations' routines before a `CREATE FUNCTION`, to find the one
    /// it creates.
    before_routines: HashSet<PgProcOid>,
    /// The columns of the relation an `ALTER TABLE` targets, before that
    /// statement: an `ADD COLUMN IF NOT EXISTS` that skipped an existing one
    /// defines no new type.
    before_relation: Option<PgClassOid>,
    before_columns: HashSet<i16>,
    /// Each index's key columns' order, `(descending, nulls first)`, from
    /// the `CREATE INDEX` that made it (the catalog keeps no `indoption`).
    /// An index a constraint or `CREATE TABLE` made has none: ascending,
    /// nulls last.
    orderings: HashMap<PgClassOid, Vec<(bool, bool)>>,
    comments: Vec<Comment>,
    used_comments: HashSet<usize>,
    reported_comments: HashSet<usize>,
    current_suppressed: HashSet<Rule>,
    current_span: Range<usize>,
    /// Where the statement before this one ended: the comments between the
    /// two lead into this one even when the parser's `stmt_location` starts
    /// at its first token.
    last_statement_end: usize,
    /// The database runner's setting, which decides whether a file is
    /// wrapped in a transaction (`used_transaction` also checks the file's
    /// `-- no-transaction` marker).
    use_transaction: bool,
    /// The session's `lock_timeout` is set to a non-zero value.
    lock_timeout_set: bool,
    /// A `SET LOCAL` / `set_config(…, true)` override in the open
    /// transaction: `Some(true)` for a proven non-zero timeout, `Some(false)`
    /// for zero or a value the lint cannot evaluate. `None` when the
    /// transaction has no local override.
    lock_timeout_local: Option<bool>,
    /// Whether a transaction is open: the file's runner transaction, or an
    /// explicit `BEGIN` / `START TRANSACTION`.
    transaction_open: bool,
    /// The `(session, local)` timeout state at `BEGIN`. PostgreSQL rolls GUC
    /// changes back with the transaction, so a full `ROLLBACK` restores it.
    transaction_snapshot: Option<(bool, Option<bool>)>,
    /// The `(session, local)` state at each open `SAVEPOINT`, innermost last:
    /// `ROLLBACK TO` restores it and `RELEASE` drops it.
    savepoints: Vec<(String, (bool, Option<bool>))>,
    /// Whether `lock_without_timeout` already reported a statement of the
    /// current file: at most one finding per file.
    lock_timeout_reported: bool,
    /// The statement that created each table (`CREATE TABLE`, `CREATE
    /// TABLE AS`).
    created_relations: HashMap<PgClassOid, Creator>,
    /// The `CREATE POLICY` of each policy, by table and policy name.
    created_policies: HashMap<(PgClassOid, String), Creator>,
    /// The last `ALTER TABLE … ENABLE ROW LEVEL SECURITY` of each table.
    rls_enablers: HashMap<PgClassOid, Creator>,
    /// The last `CREATE [OR REPLACE] FUNCTION / PROCEDURE` of each routine.
    created_routines: HashMap<PgProcOid, Creator>,
    /// The constraints the open transaction added `NOT VALID` to a table
    /// that existed before the file: their `ADD CONSTRAINT` still holds its
    /// lock until the transaction ends.
    not_valid_in_transaction: HashSet<PgConstraintOid>,
    /// Before a `DROP`: the parts of the tables that existed before the
    /// file (see [`MigrationLinter::dropped_parts`]).
    drop_parts: Option<Vec<(PgClassOid, String, TableParts)>>,
}

/// A table's columns, constraints, indexes, and policies, triggers and
/// rules (by name).
#[derive(PartialEq, Eq)]
struct TableParts {
    columns: HashSet<i16>,
    constraints: HashSet<PgConstraintOid>,
    indexes: HashSet<PgClassOid>,
    policies: HashSet<String>,
    /// The columns with a DEFAULT (a `DROP SEQUENCE … CASCADE` drops a
    /// `nextval` one).
    defaults: HashSet<i16>,
}

impl TableParts {
    fn contains_all(&self, other: &TableParts) -> bool {
        self.defaults.is_superset(&other.defaults)
            && self.columns.is_superset(&other.columns)
            && self.constraints.is_superset(&other.constraints)
            && self.indexes.is_superset(&other.indexes)
            && self.policies.is_superset(&other.policies)
    }
}

fn table_parts(catalog: &PgCatalog, relid: PgClassOid) -> TableParts {
    TableParts {
        columns: catalog
            .attributes_of(relid)
            .iter()
            .filter(|attribute| attribute.attnum > 0)
            .map(|attribute| attribute.attnum)
            .collect(),
        defaults: catalog
            .attributes_of(relid)
            .iter()
            .filter(|attribute| attribute.attnum > 0 && attribute.atthasdef)
            .map(|attribute| attribute.attnum)
            .collect(),
        constraints: catalog
            .iter_constraints()
            .filter(|constraint| constraint.conrelid == relid)
            .map(|constraint| constraint.oid)
            .collect(),
        indexes: catalog
            .iter_indexes()
            .filter(|index| index.indrelid == relid)
            .map(|index| index.indexrelid)
            .collect(),
        policies: catalog
            .lint_relation_policies(relid)
            .into_iter()
            .chain(catalog.lint_relation_triggers(relid))
            .chain(catalog.lint_relation_rules(relid))
            .map(str::to_owned)
            .collect(),
    }
}

impl MigrationLinter<'_> {
    fn begin_file(&mut self, file: usize, catalog: &PgCatalog) {
        self.current = file;
        // Every relation, not just the tables: the lock rule also looks at
        // indexes (`DROP INDEX`) and materialized views (`REFRESH`).
        self.pre_existing = catalog.iter_classes().map(|class| class.oid).collect();
        self.comments = comments(&self.files[file].sql);
        self.used_comments.clear();
        self.reported_comments.clear();
        self.last_statement_end = 0;
        self.lock_timeout_set = false;
        self.lock_timeout_local = None;
        self.transaction_open = self.file_runs_in_transaction();
        self.transaction_snapshot = self.transaction_open.then_some((false, None));
        self.savepoints.clear();
        self.lock_timeout_reported = false;
        self.not_valid_in_transaction.clear();
    }

    /// Report the invalid allow comments of a file whose statements never
    /// reached them (an empty file, or one that failed to parse).
    fn end_file(&mut self) {
        if self.files[self.current].lint == MigrationLint::None {
            return;
        }
        let comments = std::mem::take(&mut self.comments);
        for (i, comment) in comments.iter().enumerate() {
            if !self.used_comments.contains(&i) {
                self.report_comment_error(i, comment);
            }
        }
        self.comments = comments;
    }

    fn report_comment_error(&mut self, i: usize, comment: &Comment) {
        if !self.reported_comments.insert(i) {
            return;
        }
        let message = match &comment.kind {
            CommentKind::Malformed => "malformed typedpg-lint comment: expected \
                                       `typedpg-lint: allow(rule, ...)` and nothing after it"
                .to_owned(),
            CommentKind::Allow(names) => {
                let Some(name) = names.iter().find(|name| Rule::from_name(name).is_none()) else {
                    return;
                };
                let valid = Rule::ALL
                    .iter()
                    .map(|rule| rule.name())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "unknown lint rule `{name}` in a typedpg-lint allow comment: \
                     expected one of {valid}"
                )
            }
        };
        self.findings.push(MigrationFinding {
            file: self.current,
            finding: Finding {
                rule: Rule::InvalidAllow,
                severity: Severity::Error,
                span: comment.start..comment.end,
                message,
                help: Some(crate::invalid_allow_help(matches!(
                    comment.kind,
                    CommentKind::Malformed
                ))),
                fix: Vec::new(),
            },
        });
    }

    /// The rules the comments inside `span` suppress, reporting the invalid
    /// ones.
    fn suppressions(&mut self, span: &Range<usize>) -> HashSet<Rule> {
        let mut suppressed = HashSet::new();
        for i in 0..self.comments.len() {
            let comment = &self.comments[i];
            let inside = comment.start >= span.start && comment.start < span.end;
            // A leading comment may sit just before the parser's
            // `stmt_location`, which starts at the first token.
            let leading = comment.end <= span.start && comment.start >= self.last_statement_end;
            if !inside && !leading {
                continue;
            }
            self.used_comments.insert(i);
            match &comment.kind {
                CommentKind::Malformed => {}
                CommentKind::Allow(names) => {
                    for name in names {
                        if let Some(rule) = Rule::from_name(name) {
                            suppressed.insert(rule);
                        }
                    }
                }
            }
            let kind = match &comment.kind {
                CommentKind::Malformed => CommentKind::Malformed,
                CommentKind::Allow(names) => CommentKind::Allow(names.clone()),
            };
            let comment = Comment {
                start: comment.start,
                end: comment.end,
                kind,
            };
            self.report_comment_error(i, &comment);
        }
        suppressed
    }

    /// `span` without the whitespace and comments that lead into it.
    fn trimmed(&self, span: &Range<usize>) -> Range<usize> {
        let sql = &self.files[self.current].sql;
        let Some(text) = sql.get(span.start..span.end) else {
            return span.clone();
        };
        let Ok(scanned) = typedpg_pg_query::scan(text) else {
            return span.clone();
        };
        let tokens: Vec<_> = scanned
            .tokens
            .iter()
            .filter_map(|token| {
                if matches!(
                    token.token,
                    typedpg_pg_query::ast::Token::SqlComment
                        | typedpg_pg_query::ast::Token::CComment
                ) {
                    return None;
                }
                Some((
                    usize::try_from(token.start).ok()?,
                    usize::try_from(token.end).ok()?,
                ))
            })
            .collect();
        let (Some((first, _)), Some((_, last))) = (tokens.first(), tokens.last()) else {
            return span.clone();
        };
        span.start + first..span.start + last
    }

    fn report(&mut self, rule: Rule, span: Range<usize>, raw: RawFinding) {
        let Some(severity) = self.options.level(rule) else {
            return;
        };
        // Every finding tells its reader what to do; a rule's test that
        // misses one fails here rather than shipping a bare message.
        #[cfg(test)]
        assert!(raw.help.is_some(), "the {rule} finding has no help");
        if self.current_suppressed.contains(&rule) {
            return;
        }
        self.findings.push(MigrationFinding {
            file: self.current,
            finding: Finding {
                rule,
                severity,
                span,
                message: raw.message,
                help: raw.help,
                fix: Vec::new(),
            },
        });
    }

    fn table(
        &self,
        catalog: &PgCatalog,
        relation: &typedpg_pg_query::ast::RangeVar,
    ) -> Option<(PgClassOid, String)> {
        let schema = (!relation.schemaname.is_empty()).then_some(relation.schemaname.as_str());
        let class = catalog.resolve_table(schema, &relation.relname)?;
        if !self.pre_existing.contains(&class.oid)
            || !matches!(
                class.relkind,
                RelKind::Table | RelKind::Partitioned | RelKind::ForeignTable
            )
        {
            return None;
        }
        Some((class.oid, qualified_name(catalog, class)))
    }

    fn statement_rules(&mut self, catalog: &PgCatalog, statement: &MigrationStatement<'_>) {
        if self.files[self.current].lint != MigrationLint::All {
            return;
        }
        // A `SET`/`RESET`/`set_config` of `lock_timeout` changes it for the
        // statements that follow, and `BEGIN`/`COMMIT` decide how long a
        // LOCAL setting — and an `ADD CONSTRAINT`'s lock — lasts, whichever
        // rules are enabled.
        self.track_lock_timeout(catalog, statement.node);
        for rule in [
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
        ] {
            if self.options.level(rule).is_none() || self.current_suppressed.contains(&rule) {
                continue;
            }
            let findings = match (rule, statement.node) {
                (Rule::CreateIndexBlocking, N::IndexStmt(index)) => {
                    self.create_index_blocking(catalog, index, false)
                }
                (Rule::CreateIndexBlocking, N::AlterTableStmt(alter)) => {
                    let mut found = self.constraint_index_blocking(catalog, alter, false);
                    found.extend(self.alter_type_index_rebuilds(catalog, alter));
                    found
                }
                (Rule::AddConstraintScan, N::AlterTableStmt(alter)) => {
                    self.add_constraint_scan(catalog, alter)
                }
                (Rule::AddConstraintScan, N::AlterDomainStmt(alter)) => {
                    self.domain_validating(catalog, alter)
                }
                (Rule::SetNotNullScan, N::AlterTableStmt(alter)) => {
                    self.set_not_null_scan(catalog, alter)
                }
                (Rule::AlterTableRewrite, N::AlterTableStmt(alter)) => {
                    self.alter_table_rewrite(catalog, alter)
                }
                (Rule::LockWithoutTimeout, _) => self.lock_without_timeout(catalog, statement.node),
                (Rule::DropIndexBlocking, N::DropStmt(drop)) => {
                    self.drop_index_blocking(catalog, drop)
                }
                (Rule::RebuildBlocking, _) => self.rebuild_blocking(catalog, statement.node),
                (Rule::DetachPartitionBlocking, N::AlterTableStmt(alter)) => {
                    self.detach_partition_blocking(catalog, alter)
                }
                (Rule::ValidateConstraintBlocking, N::AlterTableStmt(alter)) => {
                    self.validate_constraint_blocking(catalog, alter)
                }
                (Rule::AttachPartitionScan, N::AlterTableStmt(alter)) => {
                    self.attach_partition_scan(catalog, alter)
                }
                (Rule::AttachPartitionScan, N::CreateStmt(create)) => {
                    self.partition_of_scan(catalog, create)
                }
                _ => Vec::new(),
            };
            for raw in findings {
                self.report(rule, self.current_span.clone(), raw);
            }
        }
    }

    /// `after`: whether `catalog` is the one the statement left. A
    /// partitioned table is reported from there (see
    /// [`Self::partitioned_index_builds`]), a plain one from before.
    fn create_index_blocking(
        &self,
        catalog: &PgCatalog,
        index: &typedpg_pg_query::ast::IndexStmt,
        after: bool,
    ) -> Vec<RawFinding> {
        if index.concurrent {
            return Vec::new();
        }
        let Some(relation) = index.relation.as_ref() else {
            return Vec::new();
        };
        let Some((relid, table)) = self.table(catalog, relation) else {
            return Vec::new();
        };
        let Some(class) = catalog.class_row(relid) else {
            return Vec::new();
        };
        if (class.relkind == RelKind::Partitioned) != after {
            return Vec::new();
        }
        // `CREATE INDEX IF NOT EXISTS` naming an existing relation of the
        // table's schema builds nothing.
        if !after
            && index.if_not_exists
            && !index.idxname.is_empty()
            && catalog.iter_classes().any(|other| {
                other.relname == index.idxname && other.relnamespace == class.relnamespace
            })
        {
            return Vec::new();
        }
        vec![RawFinding {
            span: 0..0,
            message: format!(
                "CREATE INDEX without CONCURRENTLY blocks writes on {table} for the whole build"
            ),
            help: Some(if after {
                partitioned_index_help(
                    catalog,
                    &self.partitions_built(catalog, relid),
                    "the same index",
                    &format!("then this CREATE INDEX on {table} adopts them instead of building"),
                )
            } else {
                "use CREATE INDEX CONCURRENTLY, in a migration whose first line is \
                 -- no-transaction"
                    .to_owned()
            }),
            fix: Vec::new(),
        }]
    }

    /// `ADD PRIMARY KEY` / `UNIQUE` / `EXCLUDE` (or a column with one) builds
    /// the constraint's index as `CREATE INDEX` does, unless it adopts one
    /// with `USING INDEX`.
    fn constraint_index_blocking(
        &self,
        catalog: &PgCatalog,
        alter: &typedpg_pg_query::ast::AlterTableStmt,
        after: bool,
    ) -> Vec<RawFinding> {
        let Some(relation) = alter.relation.as_ref() else {
            return Vec::new();
        };
        let Some((relid, table)) = self.table(catalog, relation) else {
            return Vec::new();
        };
        if catalog
            .class_row(relid)
            .is_some_and(|class| class.relkind == RelKind::Partitioned)
            != after
        {
            return Vec::new();
        }
        // The constraints that build an index: a UNIQUE / PRIMARY KEY one
        // (`true`), which can adopt an index built concurrently instead, or
        // an EXCLUDE one (`false`), which can't.
        let builds_index = |constraint: &typedpg_pg_query::ast::Constraint| match constraint.contype
        {
            _ if !constraint.indexname.is_empty() => None,
            ConstrType::ConstrPrimary | ConstrType::ConstrUnique => Some(true),
            ConstrType::ConstrExclusion => Some(false),
            _ => None,
        };
        let mut primary_key = false;
        let mut unique = false;
        let mut note = |constraint: &typedpg_pg_query::ast::Constraint| {
            if constraint.indexname.is_empty() {
                match constraint.contype {
                    ConstrType::ConstrPrimary => primary_key = true,
                    ConstrType::ConstrUnique => unique = true,
                    _ => {}
                }
            }
        };
        let mut built = Vec::new();
        for command in &alter.cmds {
            let Some(command) = alter_command(command.as_ref()) else {
                continue;
            };
            match (command.subtype, command.def.as_ref()) {
                (AlterTableType::AtAddConstraint, Some(N::Constraint(constraint))) => {
                    note(constraint);
                    built.extend(builds_index(constraint));
                }
                (AlterTableType::AtAddColumn, Some(N::ColumnDef(column))) => {
                    // `ADD COLUMN IF NOT EXISTS` on a column that existed
                    // before the statement adds nothing.
                    let existed = catalog
                        .attributes_of(relid)
                        .iter()
                        .find(|attribute| attribute.attname == column.colname)
                        .is_some_and(|attribute| {
                            !after
                                || (self.before_relation == Some(relid)
                                    && self.before_columns.contains(&attribute.attnum))
                        });
                    if command.missing_ok && existed {
                        continue;
                    }
                    built.extend(column.constraints.iter().filter_map(
                        |node| match node.as_ref() {
                            Some(N::Constraint(constraint)) => {
                                note(constraint);
                                builds_index(constraint)
                            }
                            _ => None,
                        },
                    ));
                }
                _ => {}
            }
        }
        if built.is_empty() {
            return Vec::new();
        }
        // Unlike CREATE INDEX (SHARE), ALTER TABLE builds a constraint's
        // index under ACCESS EXCLUSIVE (`AlterTableGetLockLevel`: PRIMARY
        // KEY, UNIQUE and EXCLUDE constraints, and ADD COLUMN), so reads
        // wait too.
        let help = if built.contains(&true) && after {
            let kind = match (primary_key, unique) {
                (true, false) => "PRIMARY KEY",
                (false, _) => "UNIQUE",
                (true, true) => "UNIQUE / PRIMARY KEY",
            };
            partitioned_constraint_help(
                catalog,
                &self.partitions_built(catalog, relid),
                kind,
                primary_key,
                &format!(
                    "then this ALTER TABLE on {table}, whose key must include the partition \
                     key, adopts them instead of building"
                ),
            )
        } else if built.contains(&true) {
            "CREATE UNIQUE INDEX CONCURRENTLY first (in a migration whose first line is \
             -- no-transaction), then ADD CONSTRAINT … UNIQUE / PRIMARY KEY USING INDEX, which \
             only takes the lock briefly"
                .to_owned()
        } else {
            "an EXCLUDE constraint can't adopt an index built CONCURRENTLY: add it while the \
             table is small, or when the table can be locked for the whole build"
                .to_owned()
        };
        vec![RawFinding {
            span: 0..0,
            message: format!(
                "adding the constraint builds its index under an ACCESS EXCLUSIVE lock, blocking \
                 reads and writes on {table} for the whole build"
            ),
            help: Some(help),
            fix: Vec::new(),
        }]
    }

    /// `ALTER COLUMN … TYPE` that does not rewrite the table still builds
    /// the column's indexes again when it can't reuse them
    /// (ATPostAlterTypeCleanup → TryReuseIndex → CheckIndexCompatible): an
    /// index with an expression or a predicate, a key column whose
    /// collation changes, or a partition's index attached to a partitioned
    /// one (the partitioned index is recreated, and each partition's with
    /// it). Each is built under the ACCESS EXCLUSIVE lock of the ALTER
    /// TABLE.
    fn alter_type_index_rebuilds(
        &self,
        catalog: &PgCatalog,
        alter: &typedpg_pg_query::ast::AlterTableStmt,
    ) -> Vec<RawFinding> {
        let Some(relation) = alter.relation.as_ref() else {
            return Vec::new();
        };
        let Some((relid, table)) = self.table(catalog, relation) else {
            return Vec::new();
        };
        let mut rebuilt: Vec<String> = Vec::new();
        for command in &alter.cmds {
            let Some(command) = alter_command(command.as_ref()) else {
                continue;
            };
            if command.subtype != AlterTableType::AtAlterColumnType {
                continue;
            }
            let Some(N::ColumnDef(column)) = command.def.as_ref() else {
                continue;
            };
            let Some(type_name) = column.type_name.as_ref() else {
                continue;
            };
            // A rewrite builds every index anyway: alter_table_rewrite reports it.
            if catalog.column_type_rewrites(
                relid,
                &command.name,
                type_name,
                column.raw_default.as_ref(),
            ) != Some(false)
            {
                continue;
            }
            let Some(attribute) = catalog
                .attributes_of(relid)
                .iter()
                .find(|attribute| attribute.attname == command.name)
            else {
                continue;
            };
            // A type with no collation (integer → bigint) has none to change.
            let collation_changes = attribute.attcollation.is_some()
                && new_collation(catalog, column) != attribute.attcollation;
            let mut tables = vec![relid];
            if relation.inh {
                tables.extend(descendants(catalog, relid));
            }
            for table_oid in tables {
                let Some(attnum) = catalog
                    .attributes_of(table_oid)
                    .iter()
                    .find(|attribute| attribute.attname == command.name)
                    .map(|attribute| attribute.attnum)
                else {
                    continue;
                };
                for index in catalog
                    .iter_indexes()
                    .filter(|index| index.indrelid == table_oid)
                {
                    let Some(class) = catalog.class_row(index.indexrelid) else {
                        continue;
                    };
                    if class.relkind != RelKind::Index {
                        continue;
                    }
                    let expressions: Vec<&Node> = index
                        .indexprs
                        .iter()
                        .filter_map(|expr| expr.ast.as_ref())
                        .collect();
                    let predicate = catalog.index_predicate(index.indexrelid);
                    let keyed = index.indkey.contains(&attnum);
                    let mentioned = expressions
                        .iter()
                        .copied()
                        .chain(predicate.as_ref())
                        .any(|node| mentions_column(node, &command.name));
                    if !keyed && !mentioned {
                        continue;
                    }
                    let reusable = expressions.is_empty()
                        && predicate.is_none()
                        && !collation_changes
                        && catalog.lint_index_parent(index.indexrelid).is_none();
                    if !reusable && !rebuilt.contains(&class.relname) {
                        rebuilt.push(class.relname.clone());
                    }
                }
            }
        }
        if rebuilt.is_empty() {
            return Vec::new();
        }
        let indexes = rebuilt
            .iter()
            .map(|name| quote_identifier(name))
            .collect::<Vec<_>>()
            .join(", ");
        vec![RawFinding {
            span: 0..0,
            message: format!(
                "ALTER COLUMN … TYPE builds {} {indexes} again under an ACCESS EXCLUSIVE lock, \
                 blocking reads and writes on {table} for the whole build",
                if rebuilt.len() == 1 {
                    "index"
                } else {
                    "indexes"
                }
            ),
            help: Some(
                "keep the column's collation, or add a new column, build its indexes \
                 CONCURRENTLY, backfill it in batches, then swap the columns"
                    .to_owned(),
            ),
            fix: Vec::new(),
        }]
    }

    fn add_constraint_scan(
        &self,
        catalog: &PgCatalog,
        alter: &typedpg_pg_query::ast::AlterTableStmt,
    ) -> Vec<RawFinding> {
        let Some(relation) = alter.relation.as_ref() else {
            return Vec::new();
        };
        let Some((relid, table)) = self.table(catalog, relation) else {
            return Vec::new();
        };
        // A partitioned table with no partition, or a foreign table, has no
        // rows of its own to validate.
        if !has_rows(catalog, relid) {
            return Vec::new();
        }
        let mut found = false;
        for command in &alter.cmds {
            let Some(command) = alter_command(command.as_ref()) else {
                continue;
            };
            match command.subtype {
                AlterTableType::AtAddConstraint => {
                    let Some(N::Constraint(constraint)) = command.def.as_ref() else {
                        continue;
                    };
                    if validates(constraint)
                        && !adopted_by_every_partition(catalog, relid, constraint)
                    {
                        found = true;
                    }
                }
                AlterTableType::AtAddColumn => {
                    let Some(N::ColumnDef(column)) = command.def.as_ref() else {
                        continue;
                    };
                    // `ADD COLUMN IF NOT EXISTS` on an existing column adds
                    // nothing (constraints included).
                    if catalog
                        .attributes_of(relid)
                        .iter()
                        .any(|attribute| attribute.attname == column.colname)
                    {
                        continue;
                    }
                    // PostgreSQL transforms each subcommand on its own
                    // (`ATParseTransformCmd` → `transformAlterTableStmt`,
                    // src/backend/parser/parse_utilcmd.c), so its
                    // `skipValidation` is per `ADD COLUMN`: a foreign key
                    // declared on the column is marked `skip_validation`
                    // unless `transformColumnDefinition` left a
                    // `raw_default` on that column (a DEFAULT, even NULL; a
                    // serial; a GENERATED expression). Another column's
                    // default, or an `ADD CONSTRAINT … FOREIGN KEY` in the
                    // same statement, does not matter (verified against
                    // PostgreSQL 18 and 19 by the migration oracle).
                    let skip_validation = !column_has_raw_default(column);
                    for node in &column.constraints {
                        if let Some(N::Constraint(constraint)) = node.as_ref()
                            && validates(constraint)
                            && !(skip_validation && constraint_is_foreign_key(constraint))
                        {
                            found = true;
                        }
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        if found {
            out.push(RawFinding {
                span: 0..0,
                message: format!("adding a constraint validates every row of {table} under a lock"),
                help: Some(
                    "add it NOT VALID, then VALIDATE CONSTRAINT in a later migration".to_owned(),
                ),
                fix: Vec::new(),
            });
        }
        for command in &alter.cmds {
            let Some(command) = alter_command(command.as_ref()) else {
                continue;
            };
            match (command.subtype, command.def.as_ref()) {
                // Enforcing a NOT ENFORCED CHECK or foreign key validates it
                // (ATExecAlterConstraint → QueueCheckConstraintValidation /
                // QueueFKConstraintValidation): there is no NOT VALID
                // variant.
                (AlterTableType::AtAlterConstraint, Some(N::AtAlterConstraint(change)))
                    if change.alter_enforceability && change.is_enforced =>
                {
                    let unenforced = catalog.iter_constraints().any(|constraint| {
                        constraint.conrelid == relid
                            && constraint.conname == change.conname
                            && !constraint.conenforced
                    });
                    if unenforced {
                        out.push(RawFinding {
                            span: 0..0,
                            message: format!(
                                "ALTER CONSTRAINT … ENFORCED validates every row of {table} \
                                 under a lock"
                            ),
                            help: Some(
                                "drop the constraint and add it back NOT VALID, then VALIDATE \
                                 CONSTRAINT in a later migration"
                                    .to_owned(),
                            ),
                            fix: Vec::new(),
                        });
                    }
                }
                // Detaching a partition of a table foreign keys reference
                // checks that no referencing row points into it
                // (ATDetachCheckNoForeignKeyRefs → RI_PartitionRemove_Check),
                // scanning the referencing table.
                (AlterTableType::AtDetachPartition, Some(N::PartitionCmd(partition))) => {
                    let detached = partition
                        .name
                        .as_ref()
                        .and_then(|name| resolve_relation(catalog, name))
                        .map(|class| class.oid);
                    let mut referencing: Vec<(&PgClass, bool)> = catalog
                        .iter_constraints()
                        .filter(|constraint| {
                            // A foreign key to the partitioned table, or
                            // one from a partitioned table to the partition
                            // itself (each of its partitions' clones is
                            // checked); a plain table's foreign key to the
                            // partition is not. NOT ENFORCED ones are
                            // checked too (verified on PostgreSQL 19).
                            constraint.contype == ConType::ForeignKey
                                && (constraint.confrelid == Some(relid)
                                    || (constraint.confrelid.is_some()
                                        && constraint.confrelid == detached
                                        && catalog.class_row(constraint.conrelid).is_some_and(
                                            |class| class.relkind == RelKind::Partitioned,
                                        )))
                        })
                        .filter_map(|constraint| {
                            catalog
                                .class_row(constraint.conrelid)
                                .map(|class| (class, constraint.conenforced))
                        })
                        .filter(|(class, _)| {
                            self.pre_existing.contains(&class.oid) && has_rows(catalog, class.oid)
                        })
                        .collect();
                    referencing.sort_by_key(|(class, _)| class.oid);
                    if let Some((class, _)) = referencing.first() {
                        let name = qualified_name(catalog, class);
                        // Dropped and added back, a foreign key keeps what
                        // it was: a NOT ENFORCED one added back NOT VALID
                        // would start checking new rows.
                        let enforced = referencing
                            .iter()
                            .filter(|(other, _)| other.oid == class.oid)
                            .map(|(_, enforced)| *enforced);
                        let add_back = match (
                            enforced.clone().any(|enforced| enforced),
                            enforced.into_iter().any(|enforced| !enforced),
                        ) {
                            (true, false) => "NOT VALID",
                            (false, _) => "NOT ENFORCED",
                            (true, true) => {
                                "NOT VALID (an enforced one) or NOT ENFORCED (one that was not)"
                            }
                        };
                        out.push(RawFinding {
                            span: 0..0,
                            message: format!(
                                "DETACH PARTITION checks that no row of {name} references the \
                                 partition: it validates every row of {name} under a lock"
                            ),
                            help: Some(format!(
                                "the check can't be skipped: detach while {name} is small, or \
                                 drop the foreign key first and add it back {add_back}"
                            )),
                            fix: Vec::new(),
                        });
                    }
                }
                _ => {}
            }
        }
        // A virtual generated column's new expression is checked against
        // the CHECK constraints that read it (ATExecSetExpression queues
        // their validation).
        for command in &alter.cmds {
            let Some(command) = alter_command(command.as_ref()) else {
                continue;
            };
            if command.subtype != AlterTableType::AtSetExpression {
                continue;
            }
            let Some(attribute) = catalog.attributes_of(relid).iter().find(|attribute| {
                attribute.attname == command.name
                    && attribute.attgenerated == Some(AttGenerated::Virtual)
            }) else {
                continue;
            };
            let checked = attribute.attnotnull
                || catalog.iter_constraints().any(|constraint| {
                    constraint.conrelid == relid
                        && constraint.contype == ConType::Check
                        && constraint.convalidated
                        && constraint.conenforced
                        && constraint.conkey.contains(&attribute.attnum)
                });
            if checked {
                out.push(RawFinding {
                    span: 0..0,
                    message: format!(
                        "SET EXPRESSION checks the constraints on {} with the new expression, \
                         which validates every row of {table} under a lock",
                        quote_identifier(&command.name)
                    ),
                    help: Some(
                        "drop the constraints first, change the expression, then add them back \
                         NOT VALID and VALIDATE CONSTRAINT in a later migration"
                            .to_owned(),
                    ),
                    fix: Vec::new(),
                });
            }
        }
        // ALTER COLUMN TYPE drops and re-adds the constraints that read the
        // column (ATPostAlterTypeCleanup): a validated CHECK is validated
        // again, scanning the table even when the type change rewrites
        // nothing (a rewrite checks it as it goes: alter_table_rewrite reports
        // that). A NOT VALID or NOT ENFORCED one is re-added as it was.
        let mut rechecked = Vec::new();
        for command in &alter.cmds {
            let Some(command) = alter_command(command.as_ref()) else {
                continue;
            };
            let (AlterTableType::AtAlterColumnType, Some(N::ColumnDef(column))) =
                (command.subtype, command.def.as_ref())
            else {
                continue;
            };
            let Some(type_name) = column.type_name.as_ref() else {
                continue;
            };
            if catalog.column_type_rewrites(
                relid,
                &command.name,
                type_name,
                column.raw_default.as_ref(),
            ) != Some(false)
            {
                continue;
            }
            let mut tables = vec![relid];
            if relation.inh {
                tables.extend(descendants(catalog, relid));
            }
            let checked = tables.iter().any(|&table| {
                let Some(attnum) = catalog
                    .attributes_of(table)
                    .iter()
                    .find(|attribute| attribute.attname == command.name)
                    .map(|attribute| attribute.attnum)
                else {
                    return false;
                };
                catalog.iter_constraints().any(|constraint| {
                    constraint.conrelid == table
                        && constraint.contype == ConType::Check
                        && constraint.convalidated
                        && constraint.conenforced
                        && constraint.conkey.contains(&attnum)
                })
            });
            if checked {
                rechecked.push(quote_identifier(&command.name));
            }
        }
        if !rechecked.is_empty() {
            out.push(RawFinding {
                span: 0..0,
                message: format!(
                    "ALTER COLUMN … TYPE adds the CHECK constraints on {} again, which validates \
                     every row of {table} under a lock",
                    rechecked.join(", ")
                ),
                help: Some(
                    "drop the CHECK constraints first, change the type, then add them back NOT \
                     VALID and VALIDATE CONSTRAINT in a later migration"
                        .to_owned(),
                ),
                fix: Vec::new(),
            });
        }
        out
    }

    /// `ALTER DOMAIN` adding a CHECK (not NOT VALID) or NOT NULL, or
    /// validating a constraint, checks every column of the domain under a
    /// SHARE lock on each table (validateDomainCheckConstraint /
    /// validateDomainNotNullConstraint).
    fn domain_validating(
        &self,
        catalog: &PgCatalog,
        alter: &typedpg_pg_query::ast::AlterDomainStmt,
    ) -> Vec<RawFinding> {
        use typedpg_pg_query::ast::AlterDomainType as D;
        let validates = match alter.subtype {
            D::AdSetNotNull | D::AdValidateConstraint => true,
            D::AdAddConstraint => matches!(
                alter.def.as_ref(),
                Some(N::Constraint(constraint))
                    if constraint.contype == ConstrType::ConstrNotnull
                        || (constraint.contype == ConstrType::ConstrCheck
                            && !constraint.skip_validation)
            ),
            _ => false,
        };
        if !validates {
            return Vec::new();
        }
        let Some((domain, table)) = domain_table(catalog, &self.pre_existing, &alter.type_name)
        else {
            return Vec::new();
        };
        let Some(table) = catalog
            .class_row(table)
            .map(|class| qualified_name(catalog, class))
        else {
            return Vec::new();
        };
        vec![RawFinding {
            span: 0..0,
            message: format!(
                "ALTER DOMAIN {domain} validates every row of {table} under a SHARE lock, \
                 blocking writes"
            ),
            help: Some(
                "NOT VALID doesn't help a domain (VALIDATE CONSTRAINT takes the same lock): \
                 change the domain while its tables are small, or put the CHECK on each column \
                 (NOT VALID, then VALIDATE CONSTRAINT in a later migration)"
                    .to_owned(),
            ),
            fix: Vec::new(),
        }]
    }

    fn set_not_null_scan(
        &self,
        catalog: &PgCatalog,
        alter: &typedpg_pg_query::ast::AlterTableStmt,
    ) -> Vec<RawFinding> {
        let Some(relation) = alter.relation.as_ref() else {
            return Vec::new();
        };
        let Some((relid, table)) = self.table(catalog, relation) else {
            return Vec::new();
        };
        let mut columns = Vec::new();
        let mut set_not_null = false;
        let mut virtual_columns = Vec::new();
        let mut inherited = Vec::new();
        for command in &alter.cmds {
            let Some(command) = alter_command(command.as_ref()) else {
                continue;
            };
            if let Some(finding) = self.descendants_not_null_scan(catalog, relation, relid, command)
            {
                inherited.push(finding);
                continue;
            }
            // A new virtual generated column declared NOT NULL has its
            // expression checked over every row (ATExecAddColumn sets
            // verify_new_notnull): no rewrite, but a scan. Nothing proves a
            // new column NOT NULL beforehand.
            if command.subtype == AlterTableType::AtAddColumn
                && let Some(N::ColumnDef(column)) = command.def.as_ref()
                && virtual_not_null(column)
                && !catalog
                    .attributes_of(relid)
                    .iter()
                    .any(|attribute| attribute.attname == column.colname)
            {
                virtual_columns.push(quote_identifier(&column.colname));
                continue;
            }
            // `ADD [CONSTRAINT name] NOT NULL column` is SET NOT NULL with a
            // name: it scans the same way, unless NOT VALID.
            let named: Vec<&str> = match (command.subtype, command.def.as_ref()) {
                (AlterTableType::AtSetNotNull, _) => {
                    set_not_null = true;
                    vec![command.name.as_str()]
                }
                (AlterTableType::AtAddConstraint, Some(N::Constraint(constraint)))
                    if constraint.contype == ConstrType::ConstrNotnull
                        && !constraint.skip_validation =>
                {
                    constraint
                        .keys
                        .iter()
                        .filter_map(|key| string_node(key.as_ref()))
                        .collect()
                }
                // `ADD PRIMARY KEY USING INDEX` builds nothing, but makes
                // the index's columns NOT NULL (index_check_primary_key),
                // which scans as SET NOT NULL does.
                (AlterTableType::AtAddConstraint, Some(N::Constraint(constraint)))
                    if constraint.contype == ConstrType::ConstrPrimary
                        && !constraint.indexname.is_empty() =>
                {
                    primary_key_index_columns(catalog, relid, &constraint.indexname)
                }
                _ => continue,
            };
            for column in named {
                if !not_null_without_scan(catalog, relid, column, relation.inh, 0) {
                    columns.push(quote_identifier(column));
                }
            }
        }
        let mut out = Vec::new();
        if !virtual_columns.is_empty() {
            out.push(RawFinding {
                span: 0..0,
                message: format!(
                    "adding a NOT NULL virtual generated column scans every row of {table} under \
                     a lock"
                ),
                help: Some(format!(
                    "add the column without NOT NULL, then CHECK ({} IS NOT NULL) NOT VALID, \
                     VALIDATE it, then SET NOT NULL",
                    virtual_columns.join(" IS NOT NULL AND ")
                )),
                fix: Vec::new(),
            });
        }
        if !columns.is_empty() {
            let primary_key = alter.cmds.iter().any(|command| {
                alter_command(command.as_ref()).is_some_and(|command| {
                    matches!(
                        command.def.as_ref(),
                        Some(N::Constraint(constraint))
                            if constraint.contype == ConstrType::ConstrPrimary
                                && !constraint.indexname.is_empty()
                    )
                })
            });
            let what = if set_not_null {
                "SET NOT NULL"
            } else if primary_key {
                "ADD PRIMARY KEY USING INDEX sets NOT NULL, which"
            } else {
                "adding a NOT NULL constraint"
            };
            out.push(RawFinding {
                span: 0..0,
                message: format!("{what} scans every row of {table} under a lock"),
                help: Some(format!(
                    "add CHECK ({} IS NOT NULL) NOT VALID, VALIDATE it, then SET NOT NULL",
                    columns.join(" IS NOT NULL AND ")
                )),
                fix: Vec::new(),
            });
        }
        out.extend(inherited);
        out
    }

    /// The scan of the inheriting tables `command` makes: a plain `ADD
    /// PRIMARY KEY` on an inheritance parent gives its children the columns'
    /// NOT NULL (ATPrepAddPrimaryKey), and `ALTER CONSTRAINT … INHERIT` on a
    /// NO INHERIT not-null constraint gives it to them
    /// (ATExecAlterConstrInheritability); each descendant whose column is
    /// not already proven NOT NULL is scanned.
    fn descendants_not_null_scan(
        &self,
        catalog: &PgCatalog,
        relation: &typedpg_pg_query::ast::RangeVar,
        relid: PgClassOid,
        command: &typedpg_pg_query::ast::AlterTableCmd,
    ) -> Option<RawFinding> {
        let (what, columns): (&str, Vec<String>) = match (command.subtype, command.def.as_ref()) {
            // Under ONLY every child must already be NOT NULL, or the
            // command fails. A partitioned table's partitions get the
            // primary key's index built, which other rules report.
            (AlterTableType::AtAddConstraint, Some(N::Constraint(constraint)))
                if constraint.contype == ConstrType::ConstrPrimary
                    && constraint.indexname.is_empty()
                    && relation.inh
                    && catalog
                        .class_row(relid)
                        .is_some_and(|class| class.relkind == RelKind::Table) =>
            {
                (
                    "ADD PRIMARY KEY",
                    constraint
                        .keys
                        .iter()
                        .filter_map(|key| string_node(key.as_ref()))
                        .map(str::to_owned)
                        .collect(),
                )
            }
            (AlterTableType::AtAlterConstraint, Some(N::AtAlterConstraint(change)))
                if change.alter_inheritability && !change.noinherit =>
            {
                let constraint = catalog.iter_constraints().find(|constraint| {
                    constraint.conrelid == relid
                        && constraint.conname == change.conname
                        && constraint.contype == ConType::NotNull
                        && constraint.connoinherit
                })?;
                let column = catalog
                    .attributes_of(relid)
                    .iter()
                    .find(|attribute| constraint.conkey.first() == Some(&attribute.attnum))?;
                ("ALTER CONSTRAINT … INHERIT", vec![column.attname.clone()])
            }
            _ => return None,
        };
        let mut scanned: Vec<(PgClassOid, Vec<&str>)> = Vec::new();
        let mut tree = descendants(catalog, relid);
        tree.sort();
        for child in tree {
            if !self.pre_existing.contains(&child) {
                continue;
            }
            let missing: Vec<&str> = columns
                .iter()
                .map(String::as_str)
                .filter(|column| {
                    catalog
                        .attributes_of(child)
                        .iter()
                        .any(|attribute| attribute.attname == *column)
                        && !not_null_without_scan(catalog, child, column, false, 0)
                })
                .collect();
            if !missing.is_empty() {
                scanned.push((child, missing));
            }
        }
        if scanned.is_empty() {
            return None;
        }
        let names: Vec<String> = scanned
            .iter()
            .filter_map(|(child, _)| catalog.class_row(*child))
            .map(|class| qualified_name(catalog, class))
            .collect();
        let steps: Vec<String> = scanned
            .iter()
            .zip(&names)
            .map(|((_, missing), name)| {
                let columns: Vec<String> = missing
                    .iter()
                    .map(|column| quote_identifier(column))
                    .collect();
                format!(
                    "on {name}, add CHECK ({} IS NOT NULL) NOT VALID, VALIDATE it, then SET NOT \
                     NULL",
                    columns.join(" IS NOT NULL AND ")
                )
            })
            .collect();
        Some(RawFinding {
            span: 0..0,
            message: format!(
                "{what} sets NOT NULL on the tables inheriting from {}, which scans every row of \
                 {} under a lock",
                qualified_name(catalog, catalog.class_row(relid)?),
                names.join(", ")
            ),
            help: Some(format!(
                "make the columns NOT NULL on the inheriting tables first: {}",
                steps.join("; ")
            )),
            fix: Vec::new(),
        })
    }

    fn alter_table_rewrite(
        &self,
        catalog: &PgCatalog,
        alter: &typedpg_pg_query::ast::AlterTableStmt,
    ) -> Vec<RawFinding> {
        let Some(relation) = alter.relation.as_ref() else {
            return Vec::new();
        };
        // `ALTER TYPE … ALTER ATTRIBUTE … TYPE … CASCADE` alters the column
        // of every typed table of the composite type, as ALTER COLUMN TYPE
        // does (ATPrepAlterColumnType → find_typed_table_dependencies).
        let typed = typed_tables(catalog, &self.pre_existing, alter);
        if !typed.is_empty() {
            for command in &alter.cmds {
                let Some(command) = alter_command(command.as_ref()) else {
                    continue;
                };
                let Some(N::ColumnDef(column)) = command.def.as_ref() else {
                    continue;
                };
                if command.subtype != AlterTableType::AtAlterColumnType {
                    continue;
                }
                let Some(type_name) = column.type_name.as_ref() else {
                    continue;
                };
                if let Some(&table) = typed.iter().find(|&&table| {
                    catalog
                        .column_type_rewrites(table, &command.name, type_name, None)
                        .unwrap_or(true)
                }) && let Some(class) = catalog.class_row(table)
                {
                    return vec![RawFinding {
                        span: 0..0,
                        message: format!(
                            "ALTER TABLE rewrites every row of {} under an ACCESS EXCLUSIVE lock",
                            qualified_name(catalog, class)
                        ),
                        help: Some(
                            "rewrite in steps: add a new column, backfill it in batches, then swap"
                                .to_owned(),
                        ),
                        fix: Vec::new(),
                    }];
                }
            }
            return Vec::new();
        }
        let Some((relid, table)) = self.table(catalog, relation) else {
            return Vec::new();
        };
        // SET LOGGED / UNLOGGED, SET ACCESS METHOD and SET TABLESPACE act
        // on the table's storage: a partitioned table has none (they only
        // set what its future partitions get), a foreign table neither.
        let has_storage = catalog
            .class_row(relid)
            .is_some_and(|class| class.relkind == RelKind::Table);
        // A rewrite a column change causes (ALTER TYPE, a volatile or
        // identity default, a stored generated column), and one of the whole
        // table (persistence, access method).
        let mut found = false;
        let mut table_level = false;
        let mut moved = false;
        for command in &alter.cmds {
            let Some(command) = alter_command(command.as_ref()) else {
                continue;
            };
            match command.subtype {
                AlterTableType::AtAlterColumnType => {
                    let Some(N::ColumnDef(column)) = command.def.as_ref() else {
                        continue;
                    };
                    let Some(type_name) = column.type_name.as_ref() else {
                        found = true;
                        continue;
                    };
                    // The USING expression (`column.raw_default`) is
                    // planned like PostgreSQL's ATColumnChangeRequiresRewrite
                    // does: a bare reference to the same column under a
                    // binary-coercible change computes nothing and does not
                    // rewrite.
                    if catalog
                        .column_type_rewrites(
                            relid,
                            &command.name,
                            type_name,
                            column.raw_default.as_ref(),
                        )
                        .unwrap_or(true)
                    {
                        found = true;
                    }
                }
                AlterTableType::AtAddColumn => {
                    let Some(N::ColumnDef(column)) = command.def.as_ref() else {
                        continue;
                    };
                    // `ADD COLUMN IF NOT EXISTS` on a column that already
                    // exists adds nothing: no default to evaluate, no row to
                    // rewrite.
                    if command.missing_ok
                        && catalog
                            .attributes_of(relid)
                            .iter()
                            .any(|attribute| attribute.attname == column.colname)
                    {
                        continue;
                    }
                    // `serial` expands to a `nextval()` DEFAULT, volatile:
                    // every existing row gets its own value.
                    let mut volatile_default = column_type_name(column).is_some_and(|name| {
                        matches!(
                            name,
                            "smallserial"
                                | "serial2"
                                | "serial"
                                | "serial4"
                                | "bigserial"
                                | "serial8"
                        )
                    });
                    let mut generated_stored = column.generated == "s";
                    for constraint in &column.constraints {
                        let Some(N::Constraint(constraint)) = constraint.as_ref() else {
                            continue;
                        };
                        match constraint.contype {
                            ConstrType::ConstrDefault => {
                                volatile_default |= volatile(catalog, constraint.raw_expr.as_ref());
                            }
                            // An identity column's default is the
                            // sequence's next value (`NextValueExpr`),
                            // volatile like `nextval()` (ATExecAddColumn).
                            ConstrType::ConstrIdentity => volatile_default = true,
                            ConstrType::ConstrGenerated => {
                                // `generated_kind` is `s` for a stored
                                // column (`v` is virtual, with no storage to
                                // rewrite).
                                generated_stored |= constraint.generated_kind == "s";
                            }
                            _ => {}
                        }
                    }
                    // A domain with a CHECK or NOT NULL constraint is
                    // checked on every row, which PostgreSQL does by
                    // rewriting the table (ATExecAddColumn:
                    // `DomainHasConstraints`), default or not.
                    let constrained_domain = column
                        .type_name
                        .as_ref()
                        .and_then(|type_name| catalog.lint_resolve_type_name(type_name))
                        .is_some_and(|oid| catalog.lint_domain_has_constraints(oid));
                    if generated_stored || volatile_default || constrained_domain {
                        found = true;
                    }
                }
                // A new expression for a stored generated column computes
                // every row again (ATExecSetExpression); a virtual one
                // stores nothing.
                AlterTableType::AtSetExpression => {
                    found |= catalog.attributes_of(relid).iter().any(|attribute| {
                        attribute.attname == command.name
                            && attribute.attgenerated == Some(AttGenerated::Stored)
                    });
                }
                // ATPrepChangePersistence: setting the persistence the table
                // already has does nothing; changing it rewrites the table.
                AlterTableType::AtSetLogged if has_storage => {
                    table_level |= catalog.lint_relation_persistence(relid) == 'u';
                }
                AlterTableType::AtSetUnLogged if has_storage => {
                    table_level |= catalog.lint_relation_persistence(relid) == 'p';
                }
                // ATPrepSetAccessMethod: a new access method rewrites the
                // table. The catalog does not track a table's access method,
                // so every table is taken to use `heap` (the default
                // `default_table_access_method`): `SET ACCESS METHOD heap`
                // and `SET ACCESS METHOD DEFAULT` change nothing.
                AlterTableType::AtSetAccessMethod if has_storage => {
                    table_level |= !command.name.is_empty() && command.name != "heap";
                }
                // ATExecSetTableSpace copies every block of the table and
                // its indexes. Tablespaces are not tracked, so a move to the
                // tablespace the table is already in (a no-op) is reported
                // too.
                AlterTableType::AtSetTableSpace if has_storage => moved = true,
                _ => {}
            }
        }
        // A column change rewrites the tables with storage: none when a
        // partitioned table has no partition, or for a foreign table.
        found &= has_rows(catalog, relid);
        if found || table_level {
            let help = if found {
                "rewrite in steps: add a new column, backfill it in batches, then swap"
            } else {
                "create a new table with the new setting, copy the rows in batches, then swap the \
                 tables"
            };
            vec![RawFinding {
                span: 0..0,
                message: format!(
                    "ALTER TABLE rewrites every row of {table} under an ACCESS EXCLUSIVE lock"
                ),
                help: Some(help.to_owned()),
                fix: Vec::new(),
            }]
        } else if moved {
            vec![RawFinding {
                span: 0..0,
                message: format!(
                    "SET TABLESPACE copies every block of {table} under an ACCESS EXCLUSIVE lock"
                ),
                help: Some(
                    "create a new table in the new tablespace, copy the rows in batches, then swap \
                     the tables"
                        .to_owned(),
                ),
                fix: Vec::new(),
            }]
        } else {
            Vec::new()
        }
    }

    /// `DROP INDEX` without `CONCURRENTLY` takes ACCESS EXCLUSIVE on the
    /// index's table (RemoveRelations → RangeVarCallbackForDropRelation),
    /// held until the transaction ends.
    fn drop_index_blocking(
        &self,
        catalog: &PgCatalog,
        drop: &typedpg_pg_query::ast::DropStmt,
    ) -> Vec<RawFinding> {
        if drop.remove_type != ObjectType::ObjectIndex || drop.concurrent {
            return Vec::new();
        }
        let mut table = None;
        for object in &drop.objects {
            let Some(index) = object_relation(catalog, object.as_ref()) else {
                continue;
            };
            // A partitioned index cannot be dropped concurrently ("cannot
            // drop partitioned index concurrently"): there is nothing
            // better to suggest.
            if index.relkind != RelKind::Index || !self.pre_existing.contains(&index.oid) {
                continue;
            }
            let Some(parent) = catalog
                .iter_indexes()
                .find(|row| row.indexrelid == index.oid)
                .and_then(|row| catalog.class_row(row.indrelid))
            else {
                continue;
            };
            if self.pre_existing.contains(&parent.oid) {
                table = Some(qualified_name(catalog, parent));
                break;
            }
        }
        let Some(table) = table else {
            return Vec::new();
        };
        // DROP INDEX CONCURRENTLY drops one index per statement, without
        // CASCADE.
        let help = if drop.objects.len() > 1 {
            "use one DROP INDEX CONCURRENTLY per index, in a migration whose first line is \
             -- no-transaction"
        } else {
            "use DROP INDEX CONCURRENTLY, in a migration whose first line is -- no-transaction"
        };
        vec![RawFinding {
            span: 0..0,
            message: format!(
                "DROP INDEX without CONCURRENTLY takes an ACCESS EXCLUSIVE lock on {table}, \
                 blocking every query on the table"
            ),
            help: Some(help.to_owned()),
            fix: Vec::new(),
        }]
    }

    /// `REINDEX` without `CONCURRENTLY` (SHARE on the table, ACCESS
    /// EXCLUSIVE on each index), `VACUUM FULL`, `CLUSTER` and `REPACK`
    /// without `CONCURRENTLY` (ACCESS EXCLUSIVE on the table) hold their
    /// lock for the whole rebuild.
    fn rebuild_blocking(&self, catalog: &PgCatalog, node: &N) -> Vec<RawFinding> {
        let (kind, target) = match node {
            N::ReindexStmt(reindex) => {
                if option_enabled(&reindex.params, "concurrently") {
                    return Vec::new();
                }
                use typedpg_pg_query::ast::ReindexObjectType as R;
                let target = match reindex.kind {
                    R::ReindexObjectIndex | R::ReindexObjectTable => reindex
                        .relation
                        .as_ref()
                        .and_then(|relation| self.rebuilt_table(catalog, relation)),
                    R::ReindexObjectSchema => self
                        .any_pre_existing_table(catalog, Some(&reindex.name))
                        .then(|| {
                            format!("every table of schema {}", quote_identifier(&reindex.name))
                        }),
                    R::ReindexObjectDatabase => self
                        .any_pre_existing_table(catalog, None)
                        .then(|| "every table of the database".to_owned()),
                    // Only the system catalogs.
                    R::ReindexObjectSystem => None,
                };
                let Some(target) = target else {
                    return Vec::new();
                };
                return vec![RawFinding {
                    span: 0..0,
                    message: format!(
                        "REINDEX without CONCURRENTLY blocks writes on {target}, and reads that \
                         use the indexes it rebuilds, for the whole rebuild"
                    ),
                    help: Some(
                        "use REINDEX CONCURRENTLY, in a migration whose first line is \
                         -- no-transaction"
                            .to_owned(),
                    ),
                    fix: Vec::new(),
                }];
            }
            N::VacuumStmt(vacuum) => {
                if !vacuum.is_vacuumcmd || !option_enabled(&vacuum.options, "full") {
                    return Vec::new();
                }
                let target = if vacuum.rels.is_empty() {
                    self.any_pre_existing_table(catalog, None)
                        .then(|| "every table".to_owned())
                } else {
                    vacuum
                        .rels
                        .iter()
                        .find_map(|relation| match relation.as_ref()? {
                            N::VacuumRelation(relation) => {
                                self.rebuilt_table(catalog, relation.relation.as_ref()?)
                            }
                            _ => None,
                        })
                };
                ("VACUUM FULL", target)
            }
            N::RepackStmt(repack) => {
                if option_enabled(&repack.params, "concurrently") {
                    return Vec::new();
                }
                let kind = if repack.command == typedpg_pg_query::ast::RepackCommand::Cluster {
                    "CLUSTER"
                } else {
                    "REPACK"
                };
                let target = match repack
                    .relation
                    .as_ref()
                    .and_then(|relation| relation.relation.as_ref())
                {
                    Some(relation) => self.rebuilt_table(catalog, relation),
                    None => self
                        .any_pre_existing_table(catalog, None)
                        .then(|| "every table".to_owned()),
                };
                (kind, target)
            }
            _ => return Vec::new(),
        };
        let Some(target) = target else {
            return Vec::new();
        };
        vec![RawFinding {
            span: 0..0,
            message: format!(
                "{kind} rewrites {target} under an ACCESS EXCLUSIVE lock, blocking every query on \
                 it for the whole rebuild"
            ),
            help: Some(
                "use REPACK (CONCURRENTLY), in a migration whose first line is -- no-transaction"
                    .to_owned(),
            ),
            fix: Vec::new(),
        }]
    }

    /// The table a rebuild of `relation` (a table, a materialized view or an
    /// index) locks, when it existed before the file.
    fn rebuilt_table(
        &self,
        catalog: &PgCatalog,
        relation: &typedpg_pg_query::ast::RangeVar,
    ) -> Option<String> {
        let class = resolve_relation(catalog, relation)?;
        // CLUSTER / REPACK skip a materialized view with no data.
        if !self.pre_existing.contains(&class.oid) || catalog.lint_matview_unpopulated(class.oid) {
            return None;
        }
        let table = match class.relkind {
            RelKind::Index | RelKind::PartitionedIndex => catalog
                .iter_indexes()
                .find(|row| row.indexrelid == class.oid)
                .and_then(|row| catalog.class_row(row.indrelid))?,
            RelKind::Table | RelKind::Partitioned | RelKind::MaterializedView => class,
            _ => return None,
        };
        Some(qualified_name(catalog, table))
    }

    /// Whether a table (or materialized view) of a user schema — of
    /// `schema` when given — existed before the file.
    fn any_pre_existing_table(&self, catalog: &PgCatalog, schema: Option<&str>) -> bool {
        catalog.iter_classes().any(|class| {
            matches!(class.relkind, RelKind::Table | RelKind::MaterializedView)
                && self.pre_existing.contains(&class.oid)
                && catalog
                    .namespace_name(class.relnamespace)
                    .is_some_and(|name| match schema {
                        Some(schema) => name == schema,
                        None => name != "information_schema" && !name.starts_with("pg_"),
                    })
        })
    }

    /// `DETACH PARTITION` without `CONCURRENTLY` takes ACCESS EXCLUSIVE on
    /// the partitioned table and the partition (AlterTableGetLockLevel).
    fn detach_partition_blocking(
        &self,
        catalog: &PgCatalog,
        alter: &typedpg_pg_query::ast::AlterTableStmt,
    ) -> Vec<RawFinding> {
        let detaches = alter.cmds.iter().any(|command| {
            alter_command(command.as_ref()).is_some_and(|command| {
                command.subtype == AlterTableType::AtDetachPartition
                    && matches!(
                        command.def.as_ref(),
                        Some(N::PartitionCmd(partition)) if !partition.concurrent
                    )
            })
        });
        if !detaches {
            return Vec::new();
        }
        let Some((relid, table)) = alter
            .relation
            .as_ref()
            .and_then(|relation| self.table(catalog, relation))
        else {
            return Vec::new();
        };
        // DETACH PARTITION … CONCURRENTLY is refused while the table has a
        // default partition (ATExecDetachPartition).
        let help = if catalog.lint_has_default_partition(relid) {
            format!(
                "CONCURRENTLY is not allowed while {table} has a default partition: set a short \
                 lock_timeout and retry the detach on timeout"
            )
        } else {
            "use DETACH PARTITION … CONCURRENTLY, in a migration whose first line is \
             -- no-transaction"
                .to_owned()
        };
        vec![RawFinding {
            span: 0..0,
            message: format!(
                "DETACH PARTITION without CONCURRENTLY takes an ACCESS EXCLUSIVE lock on {table}, \
                 blocking every query on the partitioned table"
            ),
            help: Some(help),
            fix: Vec::new(),
        }]
    }

    /// `VALIDATE CONSTRAINT` of a constraint the same transaction added `NOT
    /// VALID`: `ADD CONSTRAINT`'s lock (ACCESS EXCLUSIVE for a CHECK, SHARE
    /// ROW EXCLUSIVE for a foreign key) is held until the transaction ends,
    /// so the validation scan runs under it, as a plain `ADD CONSTRAINT`'s
    /// would.
    fn validate_constraint_blocking(
        &self,
        catalog: &PgCatalog,
        alter: &typedpg_pg_query::ast::AlterTableStmt,
    ) -> Vec<RawFinding> {
        let Some((relid, table)) = alter
            .relation
            .as_ref()
            .and_then(|relation| self.table(catalog, relation))
        else {
            return Vec::new();
        };
        // The constraints this statement adds NOT VALID, for a VALIDATE in
        // the same statement.
        let mut added_here = HashSet::new();
        for command in &alter.cmds {
            let Some(command) = alter_command(command.as_ref()) else {
                continue;
            };
            match (command.subtype, command.def.as_ref()) {
                (AlterTableType::AtAddConstraint, Some(N::Constraint(constraint)))
                    if constraint.skip_validation && !constraint.conname.is_empty() =>
                {
                    added_here.insert(constraint.conname.as_str());
                }
                (AlterTableType::AtValidateConstraint, _) => {
                    let earlier = catalog.iter_constraints().any(|constraint| {
                        constraint.conrelid == relid
                            && constraint.conname == command.name
                            && self.not_valid_in_transaction.contains(&constraint.oid)
                    });
                    if !earlier && !added_here.contains(command.name.as_str()) {
                        continue;
                    }
                    return vec![RawFinding {
                        span: 0..0,
                        message: format!(
                            "VALIDATE CONSTRAINT {} runs in the transaction that added it NOT \
                             VALID: ADD CONSTRAINT's lock on {table} is still held, so the scan \
                             blocks writes on the table",
                            quote_identifier(&command.name)
                        ),
                        help: Some(
                            "validate it in a later migration (or after a COMMIT), where VALIDATE \
                             CONSTRAINT only takes a SHARE UPDATE EXCLUSIVE lock"
                                .to_owned(),
                        ),
                        fix: Vec::new(),
                    }];
                }
                _ => {}
            }
        }
        Vec::new()
    }

    /// `ATTACH PARTITION` scans the partition (under ACCESS EXCLUSIVE) to
    /// check every row fits the bound, unless its constraints imply the
    /// partition constraint (PartConstraintImpliedByRelConstraint), which
    /// the analyzer proves as PostgreSQL does
    /// (`PgCatalog::lint_attach_partition_scans`). A default partition next
    /// to the new one is scanned too, unless its own constraints exclude
    /// the new bound (`PgCatalog::lint_default_partition_scans`).
    fn attach_partition_scan(
        &self,
        catalog: &PgCatalog,
        alter: &typedpg_pg_query::ast::AlterTableStmt,
    ) -> Vec<RawFinding> {
        let Some(parent) = alter
            .relation
            .as_ref()
            .and_then(|relation| resolve_relation(catalog, relation))
        else {
            return Vec::new();
        };
        if catalog.lint_partition_key_columns(parent.oid).is_none() {
            return Vec::new();
        }
        for command in &alter.cmds {
            let Some(command) = alter_command(command.as_ref()) else {
                continue;
            };
            if command.subtype != AlterTableType::AtAttachPartition {
                continue;
            }
            let Some(N::PartitionCmd(partition)) = command.def.as_ref() else {
                continue;
            };
            let (Some(class), Some(bound)) = (
                partition
                    .name
                    .as_ref()
                    .and_then(|relation| resolve_relation(catalog, relation)),
                partition.bound.as_ref(),
            ) else {
                continue;
            };
            if !self.pre_existing.contains(&class.oid)
                || !matches!(class.relkind, RelKind::Table | RelKind::Partitioned)
            {
                continue;
            }
            let name = qualified_name(catalog, class);
            let mut found = Vec::new();
            if catalog.lint_attach_partition_scans(parent.oid, class.oid, bound) {
                let help = if bound.strategy == "h" {
                    format!(
                        "no CHECK constraint can imply a hash partition's bound: attach \
                         {name} while it is empty, or create the partition with PARTITION OF \
                         and copy the rows into it"
                    )
                } else if bound.is_default {
                    format!(
                        "first add a CHECK constraint on {name} that excludes every other \
                         partition's bound (NOT VALID, then VALIDATE CONSTRAINT in an earlier \
                         migration): PostgreSQL then skips the scan"
                    )
                } else {
                    format!(
                        "first add a CHECK constraint on {name} that implies the bound, with \
                         NOT NULL on the key columns (NOT VALID, then VALIDATE CONSTRAINT in an \
                         earlier migration): PostgreSQL then skips the scan"
                    )
                };
                found.push(RawFinding {
                    span: 0..0,
                    message: format!(
                        "ATTACH PARTITION scans every row of {name} under an ACCESS EXCLUSIVE \
                         lock to check it fits the partition bound"
                    ),
                    help: Some(help),
                    fix: Vec::new(),
                });
            }
            // A default partition holds the rows no other partition takes:
            // PostgreSQL scans it, under the same lock, for rows that belong
            // to the new partition, unless its constraints exclude the new
            // bound (check_default_partition_contents).
            if !bound.is_default
                && let Some(default) = catalog
                    .lint_default_partition(parent.oid)
                    .filter(|default| self.pre_existing.contains(default))
                    .filter(|&default| {
                        catalog.lint_default_partition_scans(parent.oid, default, bound)
                    })
                    .and_then(|default| catalog.class_row(default))
            {
                let default_name = qualified_name(catalog, default);
                found.push(RawFinding {
                    span: 0..0,
                    message: format!(
                        "ATTACH PARTITION scans every row of the default partition \
                         {default_name} under an ACCESS EXCLUSIVE lock, for rows that belong to \
                         {name}"
                    ),
                    help: Some(default_help(&default_name)),
                    fix: Vec::new(),
                });
            }
            if !found.is_empty() {
                return found;
            }
        }
        Vec::new()
    }

    /// `CREATE TABLE … PARTITION OF` with a bound scans the default
    /// partition, as ATTACH PARTITION does (DefineRelation →
    /// check_default_partition_contents), under ACCESS EXCLUSIVE.
    fn partition_of_scan(
        &self,
        catalog: &PgCatalog,
        create: &typedpg_pg_query::ast::CreateStmt,
    ) -> Vec<RawFinding> {
        let Some(bound) = create.partbound.as_ref() else {
            return Vec::new();
        };
        if bound.is_default {
            return Vec::new();
        }
        let Some(parent) = create
            .inh_relations
            .iter()
            .find_map(|node| match node.as_ref() {
                Some(N::RangeVar(relation)) => resolve_relation(catalog, relation),
                _ => None,
            })
        else {
            return Vec::new();
        };
        let Some(default) = catalog
            .lint_default_partition(parent.oid)
            .filter(|default| self.pre_existing.contains(default))
            .filter(|&default| catalog.lint_default_partition_scans(parent.oid, default, bound))
            .and_then(|default| catalog.class_row(default))
        else {
            return Vec::new();
        };
        let name = create
            .relation
            .as_ref()
            .map(|relation| relation.relname.as_str())
            .unwrap_or_default();
        let default_name = qualified_name(catalog, default);
        vec![RawFinding {
            span: 0..0,
            message: format!(
                "CREATE TABLE … PARTITION OF scans every row of the default partition \
                 {default_name} under an ACCESS EXCLUSIVE lock, for rows that belong to {}",
                quote_identifier(name)
            ),
            help: Some(default_help(&default_name)),
            fix: Vec::new(),
        }]
    }

    /// `CREATE INDEX` or an index-building constraint on a partitioned
    /// table builds an index on each partition that has no matching one
    /// (DefineIndex's recursion adopts an equivalent index, and a
    /// partitioned table with no partitions builds nothing): reported when
    /// the statement left a new index on a partition that existed before
    /// the file.
    fn partitioned_index_builds(
        &mut self,
        catalog: &PgCatalog,
        statement: &MigrationStatement<'_>,
    ) {
        if self.options.level(Rule::CreateIndexBlocking).is_none()
            || self.current_suppressed.contains(&Rule::CreateIndexBlocking)
        {
            return;
        }
        let relation = match statement.node {
            N::IndexStmt(index) => index.relation.as_deref(),
            N::AlterTableStmt(alter) => alter.relation.as_deref(),
            _ => None,
        };
        let Some(class) = relation.and_then(|relation| resolve_relation(catalog, relation)) else {
            return;
        };
        if class.relkind != RelKind::Partitioned || !self.pre_existing.contains(&class.oid) {
            return;
        }
        if self.partitions_built(catalog, class.oid).is_empty() {
            return;
        }
        let findings = match statement.node {
            N::IndexStmt(index) => self.create_index_blocking(catalog, index, true),
            N::AlterTableStmt(alter) => self.constraint_index_blocking(catalog, alter, true),
            _ => Vec::new(),
        };
        for raw in findings {
            self.report(Rule::CreateIndexBlocking, self.current_span.clone(), raw);
        }
    }

    /// The leaf partitions below `relid`, existing before the file, that the
    /// statement left a new index on: the partitions a statement on a
    /// partitioned table built an index on.
    fn partitions_built<'c>(&self, catalog: &'c PgCatalog, relid: PgClassOid) -> Vec<&'c PgClass> {
        leaf_partitions(catalog, relid)
            .into_iter()
            .filter(|leaf| {
                self.pre_existing.contains(&leaf.oid)
                    && catalog.iter_indexes().any(|index| {
                        index.indrelid == leaf.oid
                            && index.indexrelid.get() >= self.before_oid
                            && catalog
                                .class_row(index.indexrelid)
                                .is_some_and(|index| index.relkind == RelKind::Index)
                    })
            })
            .collect()
    }

    /// `ATTACH PARTITION` of a table that lacks an index matching one of the
    /// partitioned table's builds it (AttachPartitionEnsureIndexes) under
    /// the ACCESS EXCLUSIVE lock on the table: the catalog's new indexes on
    /// it after the statement.
    fn attach_index_builds(&mut self, catalog: &PgCatalog, statement: &MigrationStatement<'_>) {
        let N::AlterTableStmt(alter) = statement.node else {
            return;
        };
        if self.options.level(Rule::CreateIndexBlocking).is_none()
            || self.current_suppressed.contains(&Rule::CreateIndexBlocking)
        {
            return;
        }
        for command in &alter.cmds {
            let Some(command) = alter_command(command.as_ref()) else {
                continue;
            };
            let (AlterTableType::AtAttachPartition, Some(N::PartitionCmd(partition))) =
                (command.subtype, command.def.as_ref())
            else {
                continue;
            };
            let Some(class) = partition
                .name
                .as_ref()
                .and_then(|relation| resolve_relation(catalog, relation))
            else {
                continue;
            };
            if !self.pre_existing.contains(&class.oid) {
                continue;
            }
            let mut tables = vec![class.oid];
            tables.extend(descendants(catalog, class.oid));
            let new_indexes: Vec<&PgIndex> = catalog
                .iter_indexes()
                .filter(|index| {
                    tables.contains(&index.indrelid)
                        && index.indexrelid.get() >= self.before_oid
                        && catalog
                            .class_row(index.indexrelid)
                            .is_some_and(|index| index.relkind == RelKind::Index)
                })
                .collect();
            let mut built: Vec<String> = new_indexes
                .iter()
                .filter_map(|index| catalog.class_row(index.indexrelid))
                .map(|index| quote_identifier(&index.relname))
                .collect();
            if built.is_empty() {
                continue;
            }
            built.sort();
            let table = qualified_name(catalog, class);
            // The tables the indexes were built on: the attached table, or
            // the leaf partitions of a partitioned one.
            let mut built_on: Vec<&PgClass> = new_indexes
                .iter()
                .filter_map(|index| catalog.class_row(index.indrelid))
                .collect();
            built_on.sort_by_key(|class| class.oid);
            built_on.dedup_by_key(|class| class.oid);
            // AttachPartitionEnsureIndexes adopts a constraint's index only
            // when it backs a constraint of the same kind.
            let (constraints, plain): (Vec<&PgIndex>, Vec<&PgIndex>) = new_indexes
                .iter()
                .partition(|index| catalog.index_backs_constraint(index.indexrelid));
            let primary_key = constraints.iter().any(|index| index.indisprimary);
            let unique = constraints.iter().any(|index| !index.indisprimary);
            let then = if plain.is_empty() {
                "ATTACH PARTITION then adopts them instead of building"
            } else {
                "build each other index the partitioned table has with CREATE INDEX \
                 CONCURRENTLY too; ATTACH PARTITION then adopts them instead of building"
            };
            let help = if primary_key || unique {
                let kind = match (primary_key, unique) {
                    (true, false) => "PRIMARY KEY",
                    (false, _) => "UNIQUE",
                    (true, true) => "UNIQUE / PRIMARY KEY",
                };
                partitioned_constraint_help(catalog, &built_on, kind, primary_key, then)
            } else if class.relkind == RelKind::Partitioned {
                partitioned_index_help(
                    catalog,
                    &built_on,
                    "each index the partitioned table has",
                    "ATTACH PARTITION then adopts them instead of building",
                )
            } else {
                format!(
                    "first CREATE INDEX CONCURRENTLY on {table} each index the partitioned \
                     table has (in a migration whose first line is -- no-transaction): \
                     ATTACH PARTITION then adopts them"
                )
            };
            self.report(
                Rule::CreateIndexBlocking,
                self.current_span.clone(),
                RawFinding {
                    span: 0..0,
                    message: format!(
                        "ATTACH PARTITION builds {} {} to match the partitioned table's, under an \
                         ACCESS EXCLUSIVE lock, blocking reads and writes on {table} for the \
                         whole build",
                        if built.len() == 1 { "index" } else { "indexes" },
                        built.join(", ")
                    ),
                    help: Some(help),
                    fix: Vec::new(),
                },
            );
            return;
        }
    }

    fn lock_without_timeout(&mut self, catalog: &PgCatalog, node: &N) -> Vec<RawFinding> {
        // `statement_rules` already followed the statement's own `SET` /
        // `BEGIN` / `COMMIT`.
        if self.lock_timeout_effective() || self.lock_timeout_reported {
            return Vec::new();
        }
        let Some(target) = lock_target(catalog, &self.pre_existing, node) else {
            return Vec::new();
        };
        let Some(class) = catalog.class_row(target.relation) else {
            return Vec::new();
        };
        self.lock_timeout_reported = true;
        let kind = target.kind;
        let table = match target.index.and_then(|index| catalog.class_row(index)) {
            Some(index) => format!(
                "{} (the table of {})",
                qualified_name(catalog, class),
                qualified_name(catalog, index)
            ),
            None => qualified_name(catalog, class),
        };
        vec![self.lock_timeout_finding(kind, &table, target.blocks_reads)]
    }

    fn lock_timeout_finding(&self, kind: &str, table: &str, blocks_reads: bool) -> RawFinding {
        let blocked = if blocks_reads {
            "every query on the table"
        } else {
            "every write to the table"
        };
        let help = if self.file_runs_in_transaction() {
            "start the migration with SET LOCAL lock_timeout = '5s' and retry on timeout"
        } else {
            "start the migration with SET lock_timeout = '5s' and retry on timeout"
        };
        RawFinding {
            span: 0..0,
            message: format!(
                "{kind} waits for a lock on {table} with no lock_timeout: queued behind a long \
                 transaction, it blocks {blocked}"
            ),
            help: Some(help.to_owned()),
            fix: Vec::new(),
        }
    }

    /// What a `DROP` may take from the tables that existed before the file:
    /// each one's name, columns, constraints, indexes and policies.
    fn table_parts(&self, catalog: &PgCatalog) -> Vec<(PgClassOid, String, TableParts)> {
        let mut out: Vec<(PgClassOid, String, TableParts)> = catalog
            .iter_classes()
            .filter(|class| {
                matches!(
                    class.relkind,
                    RelKind::Table
                        | RelKind::Partitioned
                        | RelKind::ForeignTable
                        | RelKind::MaterializedView
                ) && self.pre_existing.contains(&class.oid)
            })
            .map(|class| {
                (
                    class.oid,
                    qualified_name(catalog, class),
                    table_parts(catalog, class.oid),
                )
            })
            .collect();
        out.sort_by_key(|(oid, _, _)| *oid);
        out
    }

    /// A `DROP` the lock rule has no model for (an extension, a function, a
    /// text search configuration, … with what depends on it) that dropped a
    /// table, or a column, constraint, index or policy of one, took ACCESS
    /// EXCLUSIVE on that table as it did (findDependentObjects →
    /// AcquireDeletionLock): the catalog it left, against the parts the
    /// tables had before.
    fn dropped_parts(&mut self, catalog: &PgCatalog, statement: &MigrationStatement<'_>) {
        let Some(before) = self.drop_parts.take() else {
            return;
        };
        let N::DropStmt(drop) = statement.node else {
            return;
        };
        // DROP INDEX CONCURRENTLY takes no lock that blocks writes.
        if drop.concurrent
            || self.files[self.current].lint != MigrationLint::All
            || self.options.level(Rule::LockWithoutTimeout).is_none()
            || self.current_suppressed.contains(&Rule::LockWithoutTimeout)
            || self.lock_timeout_reported
            || self.lock_timeout_effective()
        {
            return;
        }
        let Some((_, name, _)) = before.iter().find(|(oid, _, parts)| {
            catalog
                .class_row(*oid)
                .is_none_or(|_| !table_parts(catalog, *oid).contains_all(parts))
        }) else {
            return;
        };
        let kind = match drop.remove_type {
            ObjectType::ObjectExtension => "DROP EXTENSION",
            ObjectType::ObjectFunction => "DROP FUNCTION",
            ObjectType::ObjectProcedure => "DROP PROCEDURE",
            ObjectType::ObjectRoutine => "DROP ROUTINE",
            ObjectType::ObjectAggregate => "DROP AGGREGATE",
            ObjectType::ObjectOperator => "DROP OPERATOR",
            ObjectType::ObjectOpclass => "DROP OPERATOR CLASS",
            ObjectType::ObjectOpfamily => "DROP OPERATOR FAMILY",
            ObjectType::ObjectCollation => "DROP COLLATION",
            ObjectType::ObjectSequence => "DROP SEQUENCE",
            ObjectType::ObjectView => "DROP VIEW",
            ObjectType::ObjectFdw => "DROP FOREIGN DATA WRAPPER",
            ObjectType::ObjectForeignServer => "DROP SERVER",
            ObjectType::ObjectTsconfiguration => "DROP TEXT SEARCH CONFIGURATION",
            ObjectType::ObjectTsdictionary => "DROP TEXT SEARCH DICTIONARY",
            ObjectType::ObjectStatisticExt => "DROP STATISTICS",
            _ => "DROP",
        };
        self.lock_timeout_reported = true;
        let finding = self.lock_timeout_finding(kind, name, true);
        self.report(Rule::LockWithoutTimeout, self.current_span.clone(), finding);
    }

    /// Follow the `lock_timeout` and transaction state changes of `node`.
    fn track_lock_timeout(&mut self, catalog: &PgCatalog, node: &N) {
        match node {
            N::TransactionStmt(transaction) => self.track_transaction(transaction),
            N::VariableSetStmt(set) => {
                if let Some(value) =
                    lock_timeout_setting(set, self.transaction_open, self.lock_timeout_effective())
                {
                    self.set_lock_timeout(value, set.is_local);
                }
            }
            N::SelectStmt(select) => {
                if let Some((value, local)) = set_config_lock_timeout(catalog, select) {
                    self.set_lock_timeout(value, local);
                }
            }
            _ => {}
        }
    }

    /// Follow `BEGIN` / `COMMIT` / `ROLLBACK` / `SAVEPOINT` and their
    /// variants. PostgreSQL rolls GUC changes back with their transaction
    /// (or subtransaction), so each `BEGIN` snapshots the timeout state,
    /// `ROLLBACK` restores the `BEGIN` snapshot, `ROLLBACK TO` restores the
    /// savepoint's, and `RELEASE` drops it. A `COMMIT` keeps the session
    /// value and drops the local one.
    fn track_transaction(&mut self, transaction: &typedpg_pg_query::ast::TransactionStmt) {
        match transaction.kind {
            TransactionStmtKind::TransStmtBegin | TransactionStmtKind::TransStmtStart => {
                // `BEGIN` inside an open transaction is a warning and does
                // nothing; only an outer one starts a new snapshot.
                if !self.transaction_open {
                    self.transaction_open = true;
                    self.transaction_snapshot =
                        Some((self.lock_timeout_set, self.lock_timeout_local));
                    self.savepoints.clear();
                }
            }
            TransactionStmtKind::TransStmtCommit => {
                self.end_transaction(false);
                self.begin_chain(transaction.chain);
            }
            TransactionStmtKind::TransStmtRollback => {
                self.end_transaction(true);
                self.begin_chain(transaction.chain);
            }
            TransactionStmtKind::TransStmtSavepoint => {
                if self.transaction_open && !transaction.savepoint_name.is_empty() {
                    self.savepoints.push((
                        transaction.savepoint_name.clone(),
                        (self.lock_timeout_set, self.lock_timeout_local),
                    ));
                } else {
                    self.reset_lock_timeout_proof();
                }
            }
            TransactionStmtKind::TransStmtRelease => {
                let Some(index) = self.savepoint_index(&transaction.savepoint_name) else {
                    self.reset_lock_timeout_proof();
                    return;
                };
                self.savepoints.truncate(index);
            }
            TransactionStmtKind::TransStmtRollbackTo => {
                let Some(index) = self.savepoint_index(&transaction.savepoint_name) else {
                    self.reset_lock_timeout_proof();
                    return;
                };
                // `ROLLBACK TO` keeps the savepoint itself defined (so the
                // same point can be rolled back to again) and destroys the
                // ones established after it.
                let (_, snapshot) = self.savepoints[index].clone();
                self.lock_timeout_set = snapshot.0;
                self.lock_timeout_local = snapshot.1;
                self.savepoints.truncate(index + 1);
            }
            // Two-phase commit moves the transaction's changes outside this
            // file's reach: do not claim any timeout survives it.
            TransactionStmtKind::TransStmtPrepare
            | TransactionStmtKind::TransStmtCommitPrepared
            | TransactionStmtKind::TransStmtRollbackPrepared => self.reset_lock_timeout_proof(),
        }
    }

    /// The index of the innermost open savepoint named `name`.
    fn savepoint_index(&self, name: &str) -> Option<usize> {
        if !self.transaction_open || name.is_empty() {
            return None;
        }
        self.savepoints.iter().rposition(|(open, _)| open == name)
    }

    /// Finish the open transaction: `ROLLBACK` restores the state from
    /// `BEGIN`, `COMMIT` keeps the session value. Either way the local
    /// override and every savepoint are gone.
    fn end_transaction(&mut self, rollback: bool) {
        if self.transaction_open
            && rollback
            && let Some((session, _)) = self.transaction_snapshot
        {
            self.lock_timeout_set = session;
        }
        self.transaction_open = false;
        self.lock_timeout_local = None;
        self.transaction_snapshot = None;
        self.savepoints.clear();
        self.not_valid_in_transaction.clear();
    }

    /// Start a new transaction after `COMMIT AND CHAIN` / `ROLLBACK AND
    /// CHAIN`, snapshotting the value the previous transaction left.
    fn begin_chain(&mut self, chain: bool) {
        if !chain {
            return;
        }
        self.transaction_open = true;
        self.transaction_snapshot = Some((self.lock_timeout_set, None));
        self.lock_timeout_local = None;
        self.savepoints.clear();
        self.not_valid_in_transaction.clear();
    }

    /// Forget every proof that a timeout is set: a statement this tracker
    /// cannot model leaves the state unknown, so the next blocking statement
    /// reports instead of staying silent on a false claim.
    fn reset_lock_timeout_proof(&mut self) {
        self.lock_timeout_set = false;
        self.lock_timeout_local = None;
        self.transaction_open = false;
        self.transaction_snapshot = None;
        self.savepoints.clear();
        self.not_valid_in_transaction.clear();
    }

    /// Apply a `SET` (session) or `SET LOCAL` / `set_config(…, true)`
    /// (transaction) of `lock_timeout`. `None` is a value the lint cannot
    /// evaluate: it clears any earlier proof.
    fn set_lock_timeout(&mut self, value: Option<bool>, local: bool) {
        let value = value.unwrap_or(false);
        if local {
            // Outside a transaction block `SET LOCAL` warns and does
            // nothing.
            if self.transaction_open {
                self.lock_timeout_local = Some(value);
            }
        } else {
            self.lock_timeout_set = value;
            self.lock_timeout_local = None;
        }
    }

    /// The timeout the next statement runs with.
    fn lock_timeout_effective(&self) -> bool {
        if self.transaction_open {
            self.lock_timeout_local.unwrap_or(self.lock_timeout_set)
        } else {
            self.lock_timeout_set
        }
    }

    /// Whether the current file runs inside the runner's transaction.
    fn file_runs_in_transaction(&self) -> bool {
        self.use_transaction
            && !typedpg_core::migration_marker::has_no_transaction_marker(
                &self.files[self.current].sql,
            )
    }

    fn track_column_creators(&mut self, catalog: &PgCatalog, statement: &MigrationStatement<'_>) {
        match statement.node {
            N::CreateStmt(stmt) => {
                if let Some(class) = stmt
                    .relation
                    .as_ref()
                    .and_then(|relation| resolve_relation(catalog, relation))
                {
                    // `CREATE TABLE IF NOT EXISTS` on an existing table is
                    // a no-op: its columns keep the statements that gave
                    // them their types.
                    if class.oid.get() >= self.before_oid {
                        self.record_columns(catalog, class.oid);
                    }
                }
            }
            // `CREATE TABLE … AS` / `SELECT … INTO` define every column of
            // the new relation.
            N::CreateTableAsStmt(stmt) if stmt.objtype == ObjectType::ObjectTable => {
                if let Some(class) = stmt
                    .into
                    .as_ref()
                    .and_then(|into| into.rel.as_ref())
                    .and_then(|relation| resolve_relation(catalog, relation))
                {
                    // `CREATE TABLE AS … IF NOT EXISTS` on an existing
                    // relation is a no-op too.
                    if class.oid.get() >= self.before_oid {
                        self.record_columns(catalog, class.oid);
                    }
                }
            }
            N::AlterTableStmt(alter) => {
                let Some(class) = alter
                    .relation
                    .as_ref()
                    .and_then(|relation| resolve_relation(catalog, relation))
                else {
                    return;
                };
                for command in &alter.cmds {
                    let Some(command) = alter_command(command.as_ref()) else {
                        continue;
                    };
                    let Some(def) = command.def.as_ref() else {
                        continue;
                    };
                    match command.subtype {
                        AlterTableType::AtAddColumn => {
                            let N::ColumnDef(column) = def else {
                                continue;
                            };
                            let Some(attribute) = catalog
                                .attributes_of(class.oid)
                                .iter()
                                .find(|attribute| attribute.attname == column.colname)
                            else {
                                continue;
                            };
                            // `ADD COLUMN IF NOT EXISTS` on an existing
                            // column changed no type.
                            if self.before_relation == Some(class.oid)
                                && self.before_columns.contains(&attribute.attnum)
                            {
                                continue;
                            }
                            self.record_column(class.oid, attribute.attnum);
                        }
                        AlterTableType::AtAlterColumnType => {
                            let Some(attribute) = catalog
                                .attributes_of(class.oid)
                                .iter()
                                .find(|attribute| attribute.attname == command.name)
                            else {
                                continue;
                            };
                            self.record_column(class.oid, attribute.attnum);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn record_columns(&mut self, catalog: &PgCatalog, relid: PgClassOid) {
        for attribute in catalog.attributes_of(relid) {
            if attribute.attnum > 0 {
                self.record_column(relid, attribute.attnum);
            }
        }
    }

    fn record_column(&mut self, relid: PgClassOid, attnum: i16) {
        self.column_creators.insert(
            (relid, attnum),
            Creator {
                file: self.current,
                span: self.current_span.clone(),
                suppressed: self.current_suppressed.clone(),
            },
        );
    }

    fn finish(&mut self, catalog: &PgCatalog) {
        self.schema_rule(catalog, Rule::FkWithoutIndex, |linter, catalog| {
            linter.fk_without_index(catalog)
        });
        self.schema_rule(catalog, Rule::RedundantIndex, |linter, catalog| {
            linter.redundant_index(catalog)
        });
        self.schema_rule(catalog, Rule::FkTypeMismatch, |linter, catalog| {
            linter.fk_type_mismatch(catalog)
        });
        self.schema_rule(catalog, Rule::PreferTimestamptz, |linter, catalog| {
            linter.prefer_timestamptz(catalog)
        });
        self.schema_rule(catalog, Rule::PreferIdentity, |linter, catalog| {
            linter.prefer_identity(catalog)
        });
        self.schema_rule(catalog, Rule::PreferText, |linter, catalog| {
            linter.prefer_text(catalog)
        });
        self.schema_rule(catalog, Rule::PreferBigintPk, |linter, catalog| {
            linter.prefer_bigint_pk(catalog)
        });
        self.schema_rule(catalog, Rule::PreferJsonb, |linter, catalog| {
            linter.prefer_jsonb(catalog)
        });
        self.schema_rule(catalog, Rule::UnvalidatedConstraint, |linter, catalog| {
            linter.unvalidated_constraint(catalog)
        });
        self.schema_rule(catalog, Rule::TableWithoutPrimaryKey, |linter, catalog| {
            linter.table_without_primary_key(catalog)
        });
        self.schema_rule(catalog, Rule::PolicyWithoutRls, |linter, catalog| {
            linter.policy_without_rls(catalog)
        });
        self.schema_rule(catalog, Rule::RlsWithoutPolicy, |linter, catalog| {
            linter.rls_without_policy(catalog)
        });
        self.schema_rule(
            catalog,
            Rule::SecurityDefinerWithoutSearchPath,
            |linter, catalog| linter.security_definer_without_search_path(catalog),
        );
    }

    fn schema_rule(
        &mut self,
        catalog: &PgCatalog,
        rule: Rule,
        find: impl Fn(&MigrationLinter<'_>, &PgCatalog) -> Vec<SchemaFinding>,
    ) {
        let Some(severity) = self.options.level(rule) else {
            return;
        };
        for SchemaFinding {
            object,
            raw,
            help_in_new_migration,
        } in find(self, catalog)
        {
            let creator = match object {
                CreatedObject::Constraint(oid) => self.created_constraints.get(&oid),
                CreatedObject::DomainConstraint(oid) => self.created_domain_constraints.get(&oid),
                CreatedObject::Index(oid) => self.created_indexes.get(&oid),
                CreatedObject::Column(relid, attnum) => self.column_creators.get(&(relid, attnum)),
                CreatedObject::Relation(relid) => self.created_relations.get(&relid),
                CreatedObject::Policy(relid, name) => self
                    .created_policies
                    .get(&(relid, name))
                    .or_else(|| self.created_relations.get(&relid)),
                CreatedObject::RowSecurity(relid) => self
                    .rls_enablers
                    .get(&relid)
                    .or_else(|| self.created_relations.get(&relid)),
                CreatedObject::Routine(oid) => self.created_routines.get(&oid),
            };
            let Some(creator) = creator else {
                continue;
            };
            if creator.suppressed.contains(&rule) {
                continue;
            }
            let help = if self.files[creator.file].lint == MigrationLint::SchemaOnly {
                help_in_new_migration.or(raw.help)
            } else {
                raw.help
            };
            #[cfg(test)]
            assert!(help.is_some(), "the {rule} finding has no help");
            self.findings.push(MigrationFinding {
                file: creator.file,
                finding: Finding {
                    rule,
                    severity,
                    span: creator.span.clone(),
                    message: raw.message,
                    help,
                    fix: Vec::new(),
                },
            });
        }
    }

    fn fk_without_index(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut out = Vec::new();
        // A foreign key once, as written: not the clones PostgreSQL makes of
        // it on each partition of a partitioned referencing table, and per
        // partition of a partitioned referenced table (`conparentid`).
        for constraint in catalog.iter_constraints().filter(|constraint| {
            constraint.contype == ConType::ForeignKey
                && catalog.lint_foreign_key_parent(constraint.oid).is_none()
        }) {
            let Some(class) = catalog.class_row(constraint.conrelid) else {
                continue;
            };
            let columns: Vec<&str> = constraint
                .conkey
                .iter()
                .filter_map(|&attnum| {
                    catalog
                        .attributes_of(constraint.conrelid)
                        .iter()
                        .find(|attribute| attribute.attnum == attnum)
                        .map(|attribute| attribute.attname.as_str())
                })
                .collect();
            if columns.len() != constraint.conkey.len() || columns.is_empty() {
                continue;
            }
            // A partitioned table's rows are in its leaf partitions: each
            // one needs an index the check can use (one only on the
            // partitioned table, `ON ONLY`, serves none of them). With no
            // partitions, the partitioned table's own index counts.
            let leaves = if class.relkind == RelKind::Partitioned {
                leaf_partitions(catalog, constraint.conrelid)
            } else {
                Vec::new()
            };
            let unindexed: Vec<&PgClass> = if leaves.is_empty() {
                Some(class)
                    .filter(|class| !foreign_key_indexed(catalog, class.oid, constraint, &columns))
                    .into_iter()
                    .collect()
            } else {
                leaves
                    .into_iter()
                    .filter(|leaf| !foreign_key_indexed(catalog, leaf.oid, constraint, &columns))
                    .collect()
            };
            if unindexed.is_empty() {
                continue;
            }
            let table = qualified_name(catalog, class);
            let raw_columns = columns.clone();
            let columns = columns
                .iter()
                .map(|column| quote_identifier(column))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(SchemaFinding {
                object: CreatedObject::Constraint(constraint.oid),
                raw: RawFinding {
                    span: 0..0,
                    message: format!(
                        "foreign key {} on {table} ({columns}) has no index",
                        quote_identifier(&constraint.conname)
                    ),
                    help: Some(format!("CREATE INDEX ON {table} ({columns})")),
                    fix: Vec::new(),
                },
                help_in_new_migration: Some(if class.relkind != RelKind::Partitioned {
                    format!(
                        "CREATE INDEX CONCURRENTLY ON {table} ({columns}), in a new migration \
                         whose first line is -- no-transaction"
                    )
                } else if unindexed.iter().any(|leaf| leaf.oid != class.oid) {
                    // CREATE INDEX on the partitioned table adopts a
                    // partition's index with the same definition, and builds
                    // one on every other partition.
                    let to_build: Vec<&PgClass> = leaf_partitions(catalog, class.oid)
                        .into_iter()
                        .filter(|leaf| !has_plain_index_on(catalog, leaf.oid, &raw_columns))
                        .collect();
                    partitioned_index_help(
                        catalog,
                        &to_build,
                        &format!("an index on ({columns})"),
                        &format!("then CREATE INDEX ON {table} ({columns}) adopts them instead of building"),
                    )
                } else {
                    format!(
                        "in a new migration, CREATE INDEX ON {table} ({columns}): with no \
                         partitions, it builds nothing"
                    )
                }),
            });
        }
        out
    }

    fn fk_type_mismatch(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut out = Vec::new();
        // A foreign key once, as written: not the clones PostgreSQL makes of
        // it on each partition of a partitioned referencing table, and per
        // partition of a partitioned referenced table (`conparentid`).
        for constraint in catalog.iter_constraints().filter(|constraint| {
            constraint.contype == ConType::ForeignKey
                && catalog.lint_foreign_key_parent(constraint.oid).is_none()
        }) {
            let Some(class) = catalog.class_row(constraint.conrelid) else {
                continue;
            };
            let Some(referenced) = constraint.confrelid.and_then(|oid| catalog.class_row(oid))
            else {
                continue;
            };
            let mut mismatch = None;
            for (&conkey, &confkey) in constraint.conkey.iter().zip(&constraint.confkey) {
                let Some(attribute) = catalog
                    .attributes_of(constraint.conrelid)
                    .iter()
                    .find(|attribute| attribute.attnum == conkey)
                else {
                    continue;
                };
                let Some(referenced_attribute) = catalog
                    .attributes_of(referenced.oid)
                    .iter()
                    .find(|attribute| attribute.attnum == confkey)
                else {
                    continue;
                };
                let type_oid = base_type(catalog, attribute.atttypid);
                let referenced_type_oid = base_type(catalog, referenced_attribute.atttypid);
                if type_oid != referenced_type_oid {
                    mismatch = Some((
                        attribute,
                        referenced_attribute,
                        type_oid,
                        referenced_type_oid,
                    ));
                    break;
                }
            }
            let Some((attribute, referenced_attribute, type_oid, referenced_type_oid)) = mismatch
            else {
                continue;
            };
            let table = qualified_name(catalog, class);
            let referenced_table = qualified_name(catalog, referenced);
            let column = quote_identifier(&attribute.attname);
            let referenced_column = quote_identifier(&referenced_attribute.attname);
            let type_name = type_label(catalog, type_oid);
            let referenced_type_name = type_label(catalog, referenced_type_oid);
            out.push(SchemaFinding {
                object: CreatedObject::Constraint(constraint.oid),
                raw: RawFinding {
                    span: 0..0,
                    message: format!(
                        "foreign key {} compares {table}.{column} ({type_name}) with \
                         {referenced_table}.{referenced_column} ({referenced_type_name})",
                        quote_identifier(&constraint.conname)
                    ),
                    help: Some(format!(
                        "give {column} the type {referenced_type_name}, so the join compares \
                         without a cast"
                    )),
                    fix: Vec::new(),
                },
                help_in_new_migration: Some(format!(
                    "in a new migration, give {column} the type {referenced_type_name}, so the \
                     join compares without a cast"
                )),
            });
        }
        out
    }

    fn prefer_timestamptz(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut out = Vec::new();
        for class in reportable_tables(catalog) {
            let table = qualified_name(catalog, class);
            for attribute in columns(catalog, class) {
                if !is_pg_catalog_type(
                    catalog,
                    inner_type(catalog, attribute.atttypid),
                    "timestamp",
                ) {
                    continue;
                }
                let column = quote_identifier(&attribute.attname);
                out.push(SchemaFinding {
                    object: CreatedObject::Column(class.oid, attribute.attnum),
                    raw: RawFinding {
                        span: 0..0,
                        message: format!(
                            "{table}.{column} is timestamp without time zone: it stores no \
                             offset, so the same instant reads differently per session TimeZone"
                        ),
                        help: Some("use timestamptz".to_owned()),
                        fix: Vec::new(),
                    },
                    help_in_new_migration: Some(
                        "use timestamptz in a new migration, rewriting the values as it goes"
                            .to_owned(),
                    ),
                });
            }
        }
        out
    }

    fn prefer_identity(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut out = Vec::new();
        for class in reportable_tables(catalog) {
            let table = qualified_name(catalog, class);
            for attribute in columns(catalog, class) {
                if attribute.attidentity.is_some()
                    || !catalog.lint_column_is_serial(class.oid, attribute.attnum)
                {
                    continue;
                }
                let column = quote_identifier(&attribute.attname);
                out.push(SchemaFinding {
                    object: CreatedObject::Column(class.oid, attribute.attnum),
                    raw: RawFinding {
                        span: 0..0,
                        message: format!("{table}.{column} is a serial column"),
                        help: Some(
                            "use GENERATED BY DEFAULT AS IDENTITY: the sequence then belongs to \
                             the column (permissions, dumps, ALTER TYPE follow it)"
                                .to_owned(),
                        ),
                        fix: Vec::new(),
                    },
                    help_in_new_migration: Some(
                        "use GENERATED BY DEFAULT AS IDENTITY in a new migration".to_owned(),
                    ),
                });
            }
        }
        out
    }

    fn prefer_text(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut out = Vec::new();
        for class in reportable_tables(catalog) {
            let table = qualified_name(catalog, class);
            for attribute in columns(catalog, class) {
                let type_oid = inner_type(catalog, attribute.atttypid);
                let (kind, requires_typmod) = if is_pg_catalog_type(catalog, type_oid, "varchar") {
                    ("varchar", true)
                } else if is_pg_catalog_type(catalog, type_oid, "bpchar") {
                    ("char", false)
                } else {
                    continue;
                };
                let typmod = catalog.lint_effective_typmod(attribute.atttypid, attribute.atttypmod);
                let Some(length) = typmod.map(|typmod| typmod - 4).or_else(|| {
                    // A bare `char` is `char(1)`; a bare `varchar` is
                    // unlimited and fine.
                    (!requires_typmod).then_some(1)
                }) else {
                    continue;
                };
                if length < 1 {
                    continue;
                }
                let column = quote_identifier(&attribute.attname);
                let array = catalog
                    .type_row(base_type(catalog, attribute.atttypid))
                    .is_some_and(|ty| ty.typcategory == TypCategory::Array);
                let brackets = if array { "[]" } else { "" };
                let message = if kind == "varchar" {
                    format!("{table}.{column} is varchar({length}){brackets}")
                } else {
                    format!("{table}.{column} is char({length}){brackets}: char pads with spaces")
                };
                // `char_length` takes one string: an array's elements have no
                // CHECK as simple to offer.
                let help = if array {
                    "use text[]".to_owned()
                } else {
                    format!(
                        "use text, with a CHECK (char_length({column}) <= {length}) if the limit \
                         matters"
                    )
                };
                out.push(SchemaFinding {
                    object: CreatedObject::Column(class.oid, attribute.attnum),
                    raw: RawFinding {
                        span: 0..0,
                        message,
                        help: Some(help.clone()),
                        fix: Vec::new(),
                    },
                    help_in_new_migration: Some(format!("{help}, in a new migration")),
                });
            }
        }
        out
    }

    fn prefer_bigint_pk(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut out = Vec::new();
        for constraint in catalog
            .iter_constraints()
            .filter(|constraint| constraint.contype == ConType::PrimaryKey)
        {
            let Some(class) = catalog.class_row(constraint.conrelid) else {
                continue;
            };
            if !is_reportable_table(catalog, class) {
                continue;
            }
            let table = qualified_name(catalog, class);
            for &attnum in &constraint.conkey {
                let Some(attribute) = columns(catalog, class)
                    .into_iter()
                    .find(|attribute| attribute.attnum == attnum)
                else {
                    continue;
                };
                let type_oid = base_type(catalog, attribute.atttypid);
                let (type_name, limit) = if is_pg_catalog_type(catalog, type_oid, "int4") {
                    ("int4", "2147483647")
                } else if is_pg_catalog_type(catalog, type_oid, "int2") {
                    ("int2", "32767")
                } else {
                    continue;
                };
                let column = quote_identifier(&attribute.attname);
                out.push(SchemaFinding {
                    object: CreatedObject::Column(class.oid, attribute.attnum),
                    raw: RawFinding {
                        span: 0..0,
                        message: format!(
                            "{table}.{column} is an {type_name} primary key: it runs out at {limit}"
                        ),
                        help: Some("use bigint".to_owned()),
                        fix: Vec::new(),
                    },
                    help_in_new_migration: Some("use bigint in a new migration".to_owned()),
                });
            }
        }
        out
    }

    fn prefer_jsonb(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut out = Vec::new();
        for class in reportable_tables(catalog) {
            let table = qualified_name(catalog, class);
            for attribute in columns(catalog, class) {
                if !is_pg_catalog_type(catalog, inner_type(catalog, attribute.atttypid), "json") {
                    continue;
                }
                let column = quote_identifier(&attribute.attname);
                out.push(SchemaFinding {
                    object: CreatedObject::Column(class.oid, attribute.attnum),
                    raw: RawFinding {
                        span: 0..0,
                        message: format!(
                            "{table}.{column} is json: it has no equality operator, so DISTINCT, \
                             GROUP BY, UNION and = fail on it, and every read parses the text again"
                        ),
                        help: Some(
                            "use jsonb, unless the exact text (key order, duplicate keys, \
                             whitespace) must be kept"
                                .to_owned(),
                        ),
                        fix: Vec::new(),
                    },
                    help_in_new_migration: Some("use jsonb in a new migration".to_owned()),
                });
            }
        }
        out
    }

    /// Tables without a primary key. A partition is skipped: it gets its
    /// partitioned table's primary key, and when that has none the parent
    /// is the one reported. An inheritance child is reported: a primary key
    /// is not inherited (only partitions clone their parent's). Temporary
    /// tables are skipped.
    /// Constraints left `NOT VALID` at the end of the migrations: rows
    /// stored before them may break them, so typedpg does not rely on
    /// them (nullability, foreign-key joins, proofs) until a
    /// `VALIDATE CONSTRAINT` checks those rows. Only a constraint's own
    /// row counts — a partition's or child's clone is validated with its
    /// parent — and a `NOT ENFORCED` one is never validated, so it is
    /// not reported. Deferrable constraints are a deliberate design (they
    /// hold at COMMIT), not reported. A domain's `NOT VALID` CHECK is, after
    /// the tables': its validation locks every table using the domain
    /// against writes (see [`Self::domain_validating`]), so the help offers
    /// a CHECK on each column too.
    fn unvalidated_constraint(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut constraints: Vec<_> = catalog
            .iter_constraints()
            .filter(|constraint| {
                matches!(
                    constraint.contype,
                    ConType::Check | ConType::ForeignKey | ConType::NotNull
                ) && constraint.conenforced
                    && !constraint.convalidated
                    && constraint.conislocal
                    && constraint.coninhcount == 0
            })
            .collect();
        constraints.sort_by_key(|constraint| constraint.oid);
        let mut out = Vec::new();
        for constraint in constraints {
            let Some(class) = catalog.class_row(constraint.conrelid) else {
                continue;
            };
            if !matches!(class.relkind, RelKind::Table | RelKind::Partitioned)
                || catalog
                    .namespace_name(class.relnamespace)
                    .is_some_and(|name| name == "information_schema" || name.starts_with("pg_"))
            {
                continue;
            }
            let table = qualified_name(catalog, class);
            let name = quote_identifier(&constraint.conname);
            let validate = format!("ALTER TABLE {table} VALIDATE CONSTRAINT {name};");
            out.push(SchemaFinding {
                object: CreatedObject::Constraint(constraint.oid),
                raw: RawFinding {
                    span: 0..0,
                    message: format!(
                        "constraint {name} on table {table} is NOT VALID: typedpg \
                         doesn't rely on it until it is validated"
                    ),
                    help: Some(format!(
                        "{validate} VALIDATE CONSTRAINT takes a SHARE UPDATE EXCLUSIVE \
                         lock, which doesn't block reads or writes"
                    )),
                    fix: Vec::new(),
                },
                help_in_new_migration: Some(format!(
                    "in a new migration: {validate} VALIDATE CONSTRAINT takes a SHARE \
                     UPDATE EXCLUSIVE lock, which doesn't block reads or writes"
                )),
            });
        }
        for (domain, oid, name) in catalog.lint_unvalidated_domain_constraints() {
            let Some(row) = catalog.type_row(domain) else {
                continue;
            };
            let Some(schema) = catalog.namespace_name(row.typnamespace) else {
                continue;
            };
            if schema == "information_schema" || schema.starts_with("pg_") {
                continue;
            }
            let domain = QualifiedName::new(schema, &row.typname).to_string();
            let name = quote_identifier(name);
            let help = format!(
                "ALTER DOMAIN {domain} VALIDATE CONSTRAINT {name}; checks every column of the \
                 domain under a SHARE lock, blocking writes to their tables: run it while they \
                 are small, or put the CHECK on each column instead (NOT VALID, then VALIDATE \
                 CONSTRAINT in a later migration)"
            );
            out.push(SchemaFinding {
                object: CreatedObject::DomainConstraint(oid),
                raw: RawFinding {
                    span: 0..0,
                    message: format!(
                        "constraint {name} on domain {domain} is NOT VALID: typedpg \
                         doesn't rely on it until it is validated"
                    ),
                    help: Some(help.clone()),
                    fix: Vec::new(),
                },
                help_in_new_migration: Some(format!("in a new migration: {help}")),
            });
        }
        out
    }

    fn table_without_primary_key(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let with_primary_key: HashSet<PgClassOid> = catalog
            .iter_constraints()
            .filter(|constraint| constraint.contype == ConType::PrimaryKey)
            .map(|constraint| constraint.conrelid)
            .collect();
        let mut tables: Vec<&PgClass> = catalog
            .iter_classes()
            .filter(|class| {
                matches!(class.relkind, RelKind::Table | RelKind::Partitioned)
                    && !with_primary_key.contains(&class.oid)
                    && catalog.lint_relation_persistence(class.oid) != 't'
                    && catalog
                        .namespace_name(class.relnamespace)
                        .is_some_and(|name| {
                            name != "information_schema" && !name.starts_with("pg_")
                        })
                    && !is_partition(catalog, class.oid)
            })
            .collect();
        tables.sort_by_key(|class| class.oid);
        tables
            .into_iter()
            .map(|class| {
                let table = qualified_name(catalog, class);
                SchemaFinding {
                    object: CreatedObject::Relation(class.oid),
                    raw: RawFinding {
                        span: 0..0,
                        message: format!("{table} has no primary key"),
                        help: Some(
                            "add a PRIMARY KEY: without one, rows have no identity (duplicates go \
                             unnoticed, and logical replication cannot publish UPDATEs and \
                             DELETEs of the table)"
                                .to_owned(),
                        ),
                        fix: Vec::new(),
                    },
                    help_in_new_migration: Some(if class.relkind != RelKind::Partitioned {
                        "in a new migration, CREATE UNIQUE INDEX CONCURRENTLY on the key, then \
                         ADD PRIMARY KEY USING INDEX"
                            .to_owned()
                    } else {
                        let leaves = leaf_partitions(catalog, class.oid);
                        let partition_key = catalog
                            .lint_partition_key_columns(class.oid)
                            .map(|columns| {
                                columns
                                    .iter()
                                    .map(|column| quote_identifier(column))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            })
                            .filter(|columns| !columns.is_empty())
                            .map_or_else(
                                || "the partition key".to_owned(),
                                |columns| format!("the partition key ({columns})"),
                            );
                        let then = format!(
                            "then ALTER TABLE {table} ADD PRIMARY KEY on the key, which must \
                             include {partition_key}, adopts them instead of building"
                        );
                        if leaves.is_empty() {
                            format!(
                                "in a new migration, ALTER TABLE {table} ADD PRIMARY KEY on the \
                                 key, which must include {partition_key}: with no partitions, it \
                                 builds nothing"
                            )
                        } else {
                            format!(
                                "in a new migration, {}",
                                partitioned_constraint_help(
                                    catalog,
                                    &leaves,
                                    "PRIMARY KEY",
                                    true,
                                    &then
                                )
                            )
                        }
                    }),
                }
            })
            .collect()
    }

    /// Policies on a table whose row-level security is off: PostgreSQL
    /// ignores them.
    fn policy_without_rls(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut out = Vec::new();
        for class in policy_tables(catalog) {
            if catalog.lint_relation_has_row_security(class.oid) {
                continue;
            }
            let policies = catalog.lint_relation_policies(class.oid);
            let Some(first) = policies.first() else {
                continue;
            };
            let table = qualified_name(catalog, class);
            let names = policies
                .iter()
                .map(|name| quote_identifier(name))
                .collect::<Vec<_>>()
                .join(", ");
            let subject = if policies.len() == 1 {
                format!("policy {names} on {table} does nothing")
            } else {
                format!("policies {names} on {table} do nothing")
            };
            out.push(SchemaFinding {
                object: CreatedObject::Policy(class.oid, (*first).to_owned()),
                raw: RawFinding {
                    span: 0..0,
                    message: format!("{subject}: row-level security is not enabled on the table"),
                    help: Some(format!("ALTER TABLE {table} ENABLE ROW LEVEL SECURITY")),
                    fix: Vec::new(),
                },
                help_in_new_migration: Some(format!(
                    "ALTER TABLE {table} ENABLE ROW LEVEL SECURITY, in a new migration"
                )),
            });
        }
        out
    }

    /// Row-level security enabled on a table with no policy: PostgreSQL
    /// then applies a default-deny policy (`get_row_security_policies`).
    fn rls_without_policy(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut tables: Vec<&PgClass> = catalog
            .iter_classes()
            .filter(|class| {
                matches!(class.relkind, RelKind::Table | RelKind::Partitioned)
                    && catalog.lint_relation_has_row_security(class.oid)
                    && catalog.lint_relation_policies(class.oid).is_empty()
            })
            .collect();
        tables.sort_by_key(|class| class.oid);
        tables
            .into_iter()
            .map(|class| {
                let table = qualified_name(catalog, class);
                let exempt = if catalog.lint_relation_forces_row_security(class.oid) {
                    "superusers and BYPASSRLS roles"
                } else {
                    "its owner, superusers and BYPASSRLS roles"
                };
                SchemaFinding {
                    object: CreatedObject::RowSecurity(class.oid),
                    raw: RawFinding {
                        span: 0..0,
                        message: format!(
                            "row-level security is enabled on {table}, which has no policy: every \
                             role but {exempt} sees no rows and can write none"
                        ),
                        help: Some(format!(
                            "CREATE POLICY for the roles that use {table}, or leave it as is if \
                             denying them is the intent"
                        )),
                        fix: Vec::new(),
                    },
                    help_in_new_migration: Some(format!(
                        "CREATE POLICY for the roles that use {table} in a new migration, or \
                         leave it as is if denying them is the intent"
                    )),
                }
            })
            .collect()
    }

    /// `SECURITY DEFINER` routines that resolve names along the caller's
    /// search path: a caller who can create objects in a schema on it (or
    /// in `pg_temp`) can shadow a table, function or operator the body uses,
    /// and run code with the owner's privileges.
    fn security_definer_without_search_path(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut out = Vec::new();
        for (oid, security_definer, caller_search_path) in catalog.lint_routine_security() {
            if !security_definer || !caller_search_path {
                continue;
            }
            let Some(proc) = catalog.pg_proc().get(&oid) else {
                continue;
            };
            let schema = catalog
                .namespace_name(proc.pronamespace)
                .unwrap_or("public");
            let name = QualifiedName::new(schema, &proc.proname).to_string();
            let kind = if proc.prokind == ProKind::Procedure {
                "procedure"
            } else {
                "function"
            };
            out.push(SchemaFinding {
                object: CreatedObject::Routine(oid),
                raw: RawFinding {
                    span: 0..0,
                    message: format!(
                        "SECURITY DEFINER {kind} {name} has no SET search_path: it runs with its \
                         owner's privileges but resolves names along the caller's search_path, \
                         where the caller can shadow them"
                    ),
                    help: Some(format!(
                        "add SET search_path = pg_catalog, pg_temp to the {kind}, and qualify the \
                         objects it uses with their schema"
                    )),
                    fix: Vec::new(),
                },
                help_in_new_migration: Some(format!(
                    "in a new migration, ALTER {} {name} SET search_path = pg_catalog, pg_temp, \
                     and qualify the objects it uses with their schema",
                    kind.to_ascii_uppercase()
                )),
            });
        }
        out
    }

    fn redundant_index(&self, catalog: &PgCatalog) -> Vec<SchemaFinding> {
        let mut indexes: Vec<&PgIndex> = catalog.iter_indexes().collect();
        indexes.sort_by_key(|index| index.indexrelid);
        // The indexes each one is redundant with, exact duplicates first,
        // then in OID order.
        let mut covered_by: HashMap<PgClassOid, Vec<&PgIndex>> = HashMap::new();
        for index in &indexes {
            // A constraint's index cannot be dropped with DROP INDEX, and ON
            // CONFLICT ON CONSTRAINT depends on it: never report it as the
            // redundant one. When it duplicates a standalone index, that
            // standalone index is the one to drop.
            if catalog.index_backs_constraint(index.indexrelid) {
                continue;
            }
            let mut covers_it: Vec<(&PgIndex, bool)> = indexes
                .iter()
                .filter_map(|other| {
                    let exact = covers(catalog, &self.orderings, index, other)?;
                    Some((*other, exact))
                })
                // Of two standalone exact duplicates, only the one created
                // later is redundant with the one already there.
                .filter(|(other, exact)| {
                    !(*exact
                        && !catalog.index_backs_constraint(other.indexrelid)
                        && self.created_later(other.indexrelid, index.indexrelid))
                })
                .collect();
            covers_it.sort_by_key(|(_, exact)| !exact);
            if !covers_it.is_empty() {
                covered_by.insert(
                    index.indexrelid,
                    covers_it.into_iter().map(|(other, _)| other).collect(),
                );
            }
        }
        // Every one of ours that something covers is reported, so each
        // finding names an index that stays: a cover that is not reported
        // itself, or, through the reported ones, the one that covers them
        // (covering is transitive). With `(email)`, `(email)` again and
        // `(email, name)`, both `(email)` indexes name `(email, name)`.
        // A partition's clone of a partitioned index can't be dropped by
        // itself: the partitioned index is the one reported.
        let reported = |oid: PgClassOid| {
            covered_by.contains_key(&oid)
                && self.created_indexes.contains_key(&oid)
                && catalog.lint_index_parent(oid).is_none()
        };
        let survivor = |index: PgClassOid| -> Option<PgClassOid> {
            let mut current = index;
            let mut seen = HashSet::from([index]);
            loop {
                let covers_it = covered_by.get(&current)?;
                let next = covers_it
                    .iter()
                    .find(|other| !reported(other.indexrelid))
                    .or_else(|| covers_it.first())?
                    .indexrelid;
                if !reported(next) || !seen.insert(next) {
                    return Some(next);
                }
                current = next;
            }
        };
        let mut out = Vec::new();
        for index in &indexes {
            if !reported(index.indexrelid) {
                continue;
            }
            let Some(other) = survivor(index.indexrelid) else {
                continue;
            };
            let (Some(name), Some(other_name)) = (
                catalog.class_row(index.indexrelid),
                catalog.class_row(other),
            ) else {
                continue;
            };
            out.push(SchemaFinding {
                object: CreatedObject::Index(index.indexrelid),
                raw: RawFinding {
                    span: 0..0,
                    message: format!(
                        "index {} is redundant with {}",
                        quote_identifier(&name.relname),
                        quote_identifier(&other_name.relname)
                    ),
                    help: Some(format!(
                        "drop the index; {} serves the same lookups",
                        quote_identifier(&other_name.relname)
                    )),
                    fix: Vec::new(),
                },
                help_in_new_migration: Some(if name.relkind == RelKind::PartitionedIndex {
                    // DROP INDEX CONCURRENTLY refuses a partitioned index;
                    // DROP INDEX locks the table and every partition below.
                    let mut tables = vec![index.indrelid];
                    tables.extend(descendants(catalog, index.indrelid));
                    let tables = tables
                        .into_iter()
                        .filter_map(|oid| catalog.class_row(oid))
                        .map(|class| qualified_name(catalog, class))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "DROP INDEX {}, in a new migration: DROP INDEX CONCURRENTLY is refused on \
                         a partitioned index, and DROP INDEX takes an ACCESS EXCLUSIVE lock on \
                         {tables} while it runs",
                        quote_identifier(&name.relname)
                    )
                } else {
                    format!(
                        "DROP INDEX CONCURRENTLY {}, in a new migration whose first line is \
                         -- no-transaction",
                        quote_identifier(&name.relname)
                    )
                }),
            });
        }
        out
    }

    /// Whether our migrations created index `a` after index `b`.
    fn created_later(&self, a: PgClassOid, b: PgClassOid) -> bool {
        match (self.created_indexes.get(&a), self.created_indexes.get(&b)) {
            (Some(a), Some(b)) => (a.file, a.span.start) > (b.file, b.span.start),
            _ => false,
        }
    }
}

impl MigrationObserver for MigrationLinter<'_> {
    fn before(&mut self, catalog: &PgCatalog, statement: &MigrationStatement<'_>) {
        // The OID the statement will hand out next: what it creates has an
        // OID at or above it (a `CREATE TABLE IF NOT EXISTS` that finds its
        // table already there creates nothing).
        self.before_oid = catalog.next_oid_value();
        if let N::CreateFunctionStmt(_) = statement.node {
            self.before_routines = catalog
                .lint_routine_security()
                .into_iter()
                .map(|(oid, _, _)| oid)
                .collect();
        }
        if self.files[self.current].lint == MigrationLint::None {
            return;
        }
        self.current_span = self.trimmed(&statement.span);
        // The comments on the statement's last line, after its `;`, are
        // its own too.
        let tail = trailing_comments_end(&self.files[self.current].sql, statement.span.end);
        self.current_suppressed = self.suppressions(&(statement.span.start..tail));
        self.before_relation = None;
        self.before_columns.clear();
        if let N::AlterTableStmt(alter) = statement.node
            && let Some(class) = alter
                .relation
                .as_ref()
                .and_then(|relation| resolve_relation(catalog, relation))
        {
            self.before_relation = Some(class.oid);
            self.before_columns = catalog
                .attributes_of(class.oid)
                .iter()
                .map(|attribute| attribute.attnum)
                .collect();
        }
        self.drop_parts = (self.files[self.current].lint == MigrationLint::All
            && matches!(statement.node, N::DropStmt(_)))
        .then(|| self.table_parts(catalog));
        if self.files[self.current].lint == MigrationLint::All {
            self.statement_rules(catalog, statement);
        }
        self.last_statement_end = tail;
    }

    fn after(&mut self, catalog: &PgCatalog, statement: &MigrationStatement<'_>) {
        let indexes: Vec<PgClassOid> = catalog
            .iter_indexes()
            .filter(|index| index.indexrelid.get() >= self.before_oid)
            .map(|index| index.indexrelid)
            .collect();
        // A `CREATE INDEX` on a partitioned table also makes its partitions'
        // indexes: all of them in the statement's order.
        if let N::IndexStmt(stmt) = statement.node {
            let order = key_order(stmt);
            for oid in &indexes {
                self.orderings.insert(*oid, order.clone());
            }
        }
        if self.files[self.current].lint == MigrationLint::None {
            return;
        }
        self.track_column_creators(catalog, statement);
        for oid in &indexes {
            self.created_indexes.insert(
                *oid,
                Creator {
                    file: self.current,
                    span: self.current_span.clone(),
                    suppressed: self.current_suppressed.clone(),
                },
            );
        }
        for constraint in catalog
            .iter_constraints()
            .filter(|constraint| constraint.oid.get() >= self.before_oid)
        {
            self.created_constraints.insert(
                constraint.oid,
                Creator {
                    file: self.current,
                    span: self.current_span.clone(),
                    suppressed: self.current_suppressed.clone(),
                },
            );
        }
        for (_, oid, _) in catalog.lint_unvalidated_domain_constraints() {
            if oid >= self.before_oid {
                self.created_domain_constraints.insert(
                    oid,
                    Creator {
                        file: self.current,
                        span: self.current_span.clone(),
                        suppressed: self.current_suppressed.clone(),
                    },
                );
            }
        }
        if self.files[self.current].lint == MigrationLint::All {
            self.attach_index_builds(catalog, statement);
            self.partitioned_index_builds(catalog, statement);
            self.dropped_parts(catalog, statement);
        }
        // A constraint added NOT VALID inside an open transaction keeps its
        // ADD CONSTRAINT lock until that transaction ends.
        if self.files[self.current].lint == MigrationLint::All
            && self.transaction_open
            && matches!(statement.node, N::AlterTableStmt(_))
        {
            for constraint in catalog.iter_constraints() {
                if !constraint.convalidated
                    && constraint.oid.get() >= self.before_oid
                    && self.pre_existing.contains(&constraint.conrelid)
                {
                    self.not_valid_in_transaction.insert(constraint.oid);
                }
            }
        }
        self.track_object_creators(catalog, statement);
        // Any other statement that made a table (`SELECT INTO`, `CREATE
        // SCHEMA … CREATE TABLE`, `EXPLAIN ANALYZE CREATE TABLE AS`, a split
        // partition, …) is its creator too.
        let created: Vec<PgClassOid> = catalog
            .iter_classes()
            .filter(|class| {
                matches!(class.relkind, RelKind::Table | RelKind::Partitioned)
                    && class.oid.get() >= self.before_oid
            })
            .map(|class| class.oid)
            .collect();
        for oid in created {
            if !self.created_relations.contains_key(&oid) {
                let creator = self.creator();
                self.created_relations.insert(oid, creator);
            }
            // Its columns, unless the statement's own tracking placed them.
            for attribute in catalog.attributes_of(oid) {
                if attribute.attnum > 0
                    && !self.column_creators.contains_key(&(oid, attribute.attnum))
                {
                    self.record_column(oid, attribute.attnum);
                }
            }
        }
    }
}

impl MigrationLinter<'_> {
    fn creator(&self) -> Creator {
        Creator {
            file: self.current,
            span: self.current_span.clone(),
            suppressed: self.current_suppressed.clone(),
        }
    }

    /// Record the statement that created a table, a policy or a routine, or
    /// enabled a table's row-level security, for the schema rules that
    /// report on them.
    fn track_object_creators(&mut self, catalog: &PgCatalog, statement: &MigrationStatement<'_>) {
        match statement.node {
            N::CreateStmt(stmt) => {
                if let Some(class) = stmt
                    .relation
                    .as_ref()
                    .and_then(|relation| resolve_relation(catalog, relation))
                    && class.oid.get() >= self.before_oid
                {
                    self.created_relations.insert(class.oid, self.creator());
                }
            }
            N::CreateTableAsStmt(stmt) if stmt.objtype == ObjectType::ObjectTable => {
                if let Some(class) = stmt
                    .into
                    .as_ref()
                    .and_then(|into| into.rel.as_ref())
                    .and_then(|relation| resolve_relation(catalog, relation))
                    && class.oid.get() >= self.before_oid
                {
                    self.created_relations.insert(class.oid, self.creator());
                }
            }
            N::CreatePolicyStmt(stmt) => {
                if let Some(class) = stmt
                    .table
                    .as_ref()
                    .and_then(|relation| resolve_relation(catalog, relation))
                {
                    self.created_policies
                        .insert((class.oid, stmt.policy_name.clone()), self.creator());
                }
            }
            N::AlterTableStmt(alter) => {
                let enables = alter.cmds.iter().any(|command| {
                    alter_command(command.as_ref()).is_some_and(|command| {
                        command.subtype == AlterTableType::AtEnableRowSecurity
                    })
                });
                if enables
                    && let Some(class) = alter
                        .relation
                        .as_ref()
                        .and_then(|relation| resolve_relation(catalog, relation))
                {
                    self.rls_enablers.insert(class.oid, self.creator());
                }
            }
            N::CreateFunctionStmt(stmt) => {
                let routines: Vec<PgProcOid> = catalog
                    .lint_routine_security()
                    .into_iter()
                    .map(|(oid, _, _)| oid)
                    .collect();
                let mut created: Vec<PgProcOid> = routines
                    .iter()
                    .copied()
                    .filter(|oid| !self.before_routines.contains(oid))
                    .collect();
                // `CREATE OR REPLACE` of an existing routine keeps its OID:
                // find it by name, when the name alone tells.
                if created.is_empty() && stmt.replace {
                    let names: Vec<&str> = stmt
                        .funcname
                        .iter()
                        .filter_map(|n| string_node(n.as_ref()))
                        .collect();
                    let (schema, name) = match names.as_slice() {
                        [name] => (None, *name),
                        [schema, name] => (Some(*schema), *name),
                        _ => return,
                    };
                    let candidates: Vec<PgProcOid> = catalog
                        .find_functions(schema, name)
                        .into_iter()
                        .map(|proc| proc.oid)
                        .filter(|oid| routines.contains(oid))
                        .collect();
                    if let [oid] = candidates.as_slice() {
                        created.push(*oid);
                    }
                }
                for oid in created {
                    self.created_routines.insert(oid, self.creator());
                }
            }
            _ => {}
        }
    }
}

fn validates(constraint: &typedpg_pg_query::ast::Constraint) -> bool {
    matches!(
        constraint.contype,
        ConstrType::ConstrForeign | ConstrType::ConstrCheck
    ) && !constraint.skip_validation
}

/// Whether a `ColumnDef` gives the column a DEFAULT: an explicit one, or the
/// `nextval()` the `serial` pseudo-types expand to.
fn column_has_default(column: &typedpg_pg_query::ast::ColumnDef) -> bool {
    column.raw_default.is_some()
        || column.constraints.iter().any(|node| {
            matches!(
                node.as_ref(),
                Some(N::Constraint(constraint))
                    if constraint.contype == ConstrType::ConstrDefault
            )
        })
        || column_type_name(column).is_some_and(|name| {
            matches!(
                name,
                "smallserial" | "serial2" | "serial" | "serial4" | "bigserial" | "serial8"
            )
        })
}

/// The last name of the column's declared type.
fn column_type_name(column: &typedpg_pg_query::ast::ColumnDef) -> Option<&str> {
    let type_name = column.type_name.as_ref()?;
    match type_name.names.last()?.as_ref()? {
        N::String(name) => Some(&name.sval),
        _ => None,
    }
}

/// Whether PostgreSQL's `transformColumnDefinition` leaves a `raw_default`
/// on the column: an explicit or serial DEFAULT, or a GENERATED expression
/// (stored or virtual, whose expression the parser stores as
/// `raw_default`). Identity columns do not get one. This is exactly the
/// condition `transformAlterTableStmt` checks to clear `skipValidation` for
/// the foreign keys of that one column.
fn column_has_raw_default(column: &typedpg_pg_query::ast::ColumnDef) -> bool {
    column_has_default(column)
        || !column.generated.is_empty()
        || column.constraints.iter().any(|node| {
            matches!(
                node.as_ref(),
                Some(N::Constraint(constraint))
                    if constraint.contype == ConstrType::ConstrGenerated
            )
        })
}

/// A column definition generated VIRTUAL (the default without STORED) and
/// declared NOT NULL.
fn virtual_not_null(column: &typedpg_pg_query::ast::ColumnDef) -> bool {
    let constraints = || {
        column
            .constraints
            .iter()
            .filter_map(|node| match node.as_ref() {
                Some(N::Constraint(constraint)) => Some(constraint),
                _ => None,
            })
    };
    constraints().any(|c| c.contype == ConstrType::ConstrGenerated && c.generated_kind != "s")
        && constraints().any(|c| c.contype == ConstrType::ConstrNotnull)
}

fn alter_command(node: Option<&Node>) -> Option<&typedpg_pg_query::ast::AlterTableCmd> {
    match node? {
        N::AlterTableCmd(command) => Some(command),
        _ => None,
    }
}

/// Resolve a `RangeVar` to the class the catalog holds now.
fn resolve_relation<'a>(
    catalog: &'a PgCatalog,
    relation: &typedpg_pg_query::ast::RangeVar,
) -> Option<&'a PgClass> {
    let schema = (!relation.schemaname.is_empty()).then_some(relation.schemaname.as_str());
    catalog.resolve_table(schema, &relation.relname)
}

/// The ordinary and partitioned tables the schema opinion rules inspect:
/// user schemas, never a partition or inheritance child (its parent's columns
/// already carry the answer).
fn reportable_tables(catalog: &PgCatalog) -> Vec<&PgClass> {
    let mut tables: Vec<&PgClass> = catalog
        .iter_classes()
        .filter(|class| is_reportable_table(catalog, class))
        .collect();
    tables.sort_by_key(|class| class.oid);
    tables
}

fn is_reportable_table(catalog: &PgCatalog, class: &PgClass) -> bool {
    matches!(class.relkind, RelKind::Table | RelKind::Partitioned)
        && catalog
            .namespace_name(class.relnamespace)
            .is_some_and(|name| name != "information_schema" && !name.starts_with("pg_"))
        && !catalog
            .pg_inherits()
            .iter()
            .any(|inherits| inherits.inhrelid == class.oid)
}

/// Whether `relid` is a partition: a child of a partitioned table.
fn is_partition(catalog: &PgCatalog, relid: PgClassOid) -> bool {
    catalog.pg_inherits().iter().any(|inherits| {
        inherits.inhrelid == relid
            && catalog
                .class_row(inherits.inhparent)
                .is_some_and(|parent| parent.relkind == RelKind::Partitioned)
    })
}

/// The tables with row-level security policies, by OID.
fn policy_tables(catalog: &PgCatalog) -> Vec<&PgClass> {
    let mut tables: Vec<&PgClass> = catalog
        .iter_classes()
        .filter(|class| {
            matches!(class.relkind, RelKind::Table | RelKind::Partitioned)
                && !catalog.lint_relation_policies(class.oid).is_empty()
        })
        .collect();
    tables.sort_by_key(|class| class.oid);
    tables
}

fn columns<'a>(catalog: &'a PgCatalog, class: &PgClass) -> Vec<&'a PgAttribute> {
    catalog
        .attributes_of(class.oid)
        .iter()
        .filter(|attribute| attribute.attnum > 0)
        .collect()
}

/// A type with its domain chain stripped: a domain over `int8` is `int8`.
fn base_type(catalog: &PgCatalog, oid: PgTypeOid) -> PgTypeOid {
    let mut current = oid;
    for _ in 0..64 {
        let Some(base) = catalog.type_row(current).and_then(|ty| ty.typbasetype) else {
            break;
        };
        current = base;
    }
    current
}

/// The element type of an array column (after domain resolution), or the
/// type itself.
fn inner_type(catalog: &PgCatalog, oid: PgTypeOid) -> PgTypeOid {
    let base = base_type(catalog, oid);
    let Some(ty) = catalog.type_row(base) else {
        return base;
    };
    if ty.typcategory != TypCategory::Array {
        return base;
    }
    ty.typelem
        .map_or(base, |element| base_type(catalog, element))
}

fn is_pg_catalog_type(catalog: &PgCatalog, oid: PgTypeOid, name: &str) -> bool {
    catalog.type_row(oid).is_some_and(|ty| {
        ty.typname == name && catalog.namespace_name(ty.typnamespace) == Some("pg_catalog")
    })
}

fn type_label(catalog: &PgCatalog, oid: PgTypeOid) -> &str {
    catalog
        .type_row(oid)
        .map_or("unknown", |ty| ty.typname.as_str())
}

/// `SELECT [pg_catalog.]set_config('lock_timeout', <value>, <is_local>)` as
/// a plain top-level statement with constant arguments: the value (`Some`
/// when the lint can evaluate it, `None` when it cannot) and whether it is
/// local to the transaction.
///
/// Only `pg_catalog.set_config` is the built-in; an unqualified name may
/// resolve to a user function when `search_path` finds one first, so it is
/// trusted only while the catalog holds no other `set_config`.
fn set_config_lock_timeout(
    catalog: &PgCatalog,
    select: &typedpg_pg_query::ast::SelectStmt,
) -> Option<(Option<bool>, bool)> {
    use typedpg_pg_query::ast::SetOperation;

    if select.op != SetOperation::SetopNone
        || !select.from_clause.is_empty()
        || select.where_clause.is_some()
        || !select.group_clause.is_empty()
        || select.having_clause.is_some()
        || !select.window_clause.is_empty()
        || !select.distinct_clause.is_empty()
        || !select.sort_clause.is_empty()
        || select.limit_count.is_some()
        || select.limit_offset.is_some()
    {
        return None;
    }
    let [target] = select.target_list.as_slice() else {
        return None;
    };
    let Some(N::ResTarget(target)) = target.as_ref() else {
        return None;
    };
    let Some(N::FuncCall(call)) = target.val.as_ref() else {
        return None;
    };
    let names: Vec<&str> = call
        .funcname
        .iter()
        .filter_map(|node| match node {
            Some(N::String(string)) => Some(string.sval.as_str()),
            _ => None,
        })
        .collect();
    if !set_config_is_builtin(catalog, &names) {
        return None;
    }
    let [setting, value, local] = call.args.as_slice() else {
        return None;
    };
    // Only a string literal (optionally cast once to `text`) has text this
    // lint knows: a cast chain evaluates the value away
    // (`'0.4'::numeric::integer::text` is `'0'`).
    if !plain_text_literal(setting.as_ref())?.eq_ignore_ascii_case("lock_timeout") {
        return None;
    }
    // An unknown `is_local` decides where the assignment lands; drop the
    // proof rather than guess.
    let Some(local) = constant_bool(local.as_ref()) else {
        return Some((None, false));
    };
    Some((set_config_value(value.as_ref()), local))
}

/// Whether the called function is PostgreSQL's `set_config`. `pg_catalog`
/// always wins when named; an unqualified `set_config` is only known to be
/// it while no user-defined function of that name exists.
fn set_config_is_builtin(catalog: &PgCatalog, names: &[&str]) -> bool {
    match names {
        ["pg_catalog", "set_config"] => true,
        ["set_config"] => !catalog.pg_proc().values().any(|proc| {
            proc.proname == "set_config"
                && catalog.namespace_name(proc.pronamespace) != Some("pg_catalog")
        }),
        _ => false,
    }
}

/// The text of a string literal, uncast or cast once to `text`.
fn plain_text_literal(node: Option<&Node>) -> Option<&str> {
    let node = match node? {
        N::TypeCast(cast) => {
            if !is_text_type(cast.type_name.as_ref()?) {
                return None;
            }
            cast.arg.as_ref()?
        }
        node => node,
    };
    match node {
        N::AConst(constant) => match constant.val.as_ref()? {
            AConstValue::String(string) => Some(&string.sval),
            _ => None,
        },
        N::String(string) => Some(&string.sval),
        _ => None,
    }
}

/// Whether a cast's target type is `text`.
fn is_text_type(type_name: &typedpg_pg_query::ast::TypeName) -> bool {
    let names: Vec<&str> = type_name
        .names
        .iter()
        .filter_map(|node| match node {
            Some(N::String(string)) => Some(string.sval.as_str()),
            _ => None,
        })
        .collect();
    matches!(names.as_slice(), ["text"] | ["pg_catalog", "text"])
}

/// The value `set_config('lock_timeout', <value>, …)` sets: `Some` for a
/// string literal (optionally cast once to `text`), `None` when another
/// expression computes it. A NULL literal resets the setting to its default
/// (`0`, disabled).
fn set_config_value(node: Option<&Node>) -> Option<bool> {
    let node = match node? {
        N::TypeCast(cast) => {
            if !is_text_type(cast.type_name.as_ref()?) {
                return None;
            }
            cast.arg.as_ref()?
        }
        node => node,
    };
    match node {
        N::AConst(constant) if constant.isnull => Some(false),
        N::AConst(constant) => match constant.val.as_ref()? {
            AConstValue::String(string) => Some(duration_nonzero(&string.sval)),
            _ => None,
        },
        N::String(string) => Some(duration_nonzero(&string.sval)),
        _ => None,
    }
}

/// The constant `node` is, through casts.
fn constant_node(node: &Node) -> Option<&Node> {
    match node {
        N::TypeCast(cast) => constant_node(cast.arg.as_ref()?),
        _ => Some(node),
    }
}

fn constant_bool(node: Option<&Node>) -> Option<bool> {
    match constant_node(node?)? {
        N::AConst(constant) => match constant.val.as_ref()? {
            AConstValue::Boolean(boolean) => Some(boolean.boolval),
            _ => None,
        },
        N::Boolean(boolean) => Some(boolean.boolval),
        _ => None,
    }
}

/// The effective value of a `SET`/`RESET` of `lock_timeout`, when the
/// statement sets it: `Some(Some(true))` for a proven non-zero value,
/// `Some(Some(false))` for zero, `DEFAULT`, `RESET` or `RESET ALL`,
/// `Some(None)` for a value the lint cannot evaluate, and `None` for
/// another setting.
///
/// `SET LOCAL` outside a transaction block is a no-op (PostgreSQL warns and
/// keeps the session value), so it is `None` when `in_transaction` is false.
fn lock_timeout_setting(
    set: &typedpg_pg_query::ast::VariableSetStmt,
    in_transaction: bool,
    effective: bool,
) -> Option<Option<bool>> {
    let kind = set.kind;
    // `RESET ALL` carries no setting name: it clears every setting,
    // `lock_timeout` included.
    if kind == VariableSetKind::VarResetAll {
        return Some(Some(false));
    }
    if !set.name.eq_ignore_ascii_case("lock_timeout") {
        return None;
    }
    if set.is_local && !in_transaction {
        return None;
    }
    match kind {
        VariableSetKind::VarSetValue => {
            Some(set.args.first().and_then(|n| setting_value(n.as_ref())))
        }
        VariableSetKind::VarSetDefault | VariableSetKind::VarReset => Some(Some(false)),
        // `SET … FROM CURRENT` keeps the value the statement runs with.
        VariableSetKind::VarSetCurrent => Some(Some(effective)),
        _ => Some(None),
    }
}

/// The value of `SET … TO <value>`: `Some` when its text is known, `None`
/// when an expression computes it.
fn setting_value(node: Option<&Node>) -> Option<bool> {
    match node? {
        N::AConst(constant) if constant.isnull => None,
        N::AConst(constant) => match constant.val.as_ref()? {
            AConstValue::Integer(value) => Some(value.ival != 0),
            AConstValue::Float(value) => Some(duration_nonzero(&value.fval)),
            AConstValue::String(value) => Some(duration_nonzero(&value.sval)),
            _ => None,
        },
        N::Integer(value) => Some(value.ival != 0),
        N::Float(value) => Some(duration_nonzero(&value.fval)),
        N::String(value) => Some(duration_nonzero(&value.sval)),
        _ => None,
    }
}

/// Whether a PostgreSQL time value (`5s`, `5000`, `0`, `1min`) is non-zero
/// once PostgreSQL has rounded it to whole milliseconds. A spelling we
/// cannot parse is taken as non-zero: the rule then stays quiet rather than
/// reporting a migration that did set a timeout.
fn duration_nonzero(value: &str) -> bool {
    duration_milliseconds(value).is_none_or(|milliseconds| milliseconds != 0)
}

/// A PostgreSQL time value in milliseconds, rounded the way `parse_int` /
/// `convert_to_base_unit` do for `lock_timeout` (guc.c): the conversion
/// rounds to the next smaller unit (a microsecond) and then to an integer
/// millisecond, with ties to even. `None` when the spelling is not a number.
///
/// `lock_timeout` is disabled exactly when the result is zero, so
/// `'0.4ms'` and `'0.5ms'` are zero but `'0.6ms'` is not.
fn duration_milliseconds(value: &str) -> Option<i64> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("default") {
        return Some(0);
    }
    let lower = value.to_ascii_lowercase();
    // Longest unit first: `min` before `ms`, `ms` / `us` before `s`.
    let unit = ["min", "us", "ms", "h", "d", "s"]
        .into_iter()
        .find(|unit| lower.ends_with(unit));
    let (number, multiplier) = match unit {
        Some("min") => (&lower[..lower.len() - 3], 60_000.0),
        Some("us") => (&lower[..lower.len() - 2], 0.001),
        Some("ms") => (&lower[..lower.len() - 2], 1.0),
        Some("h") => (&lower[..lower.len() - 1], 3_600_000.0),
        Some("d") => (&lower[..lower.len() - 1], 86_400_000.0),
        Some("s") => (&lower[..lower.len() - 1], 1_000.0),
        _ => (lower.as_str(), 1.0),
    };
    let number = parse_pg_number(number)?;
    if !number.is_finite() {
        return Some(i64::MAX);
    }
    let microseconds = (number * multiplier * 1000.0).round_ties_even();
    let milliseconds = (microseconds / 1000.0).round_ties_even();
    if !milliseconds.is_finite() {
        return Some(i64::MAX);
    }
    Some(milliseconds as i64)
}

/// The number part of a PostgreSQL setting value: decimal or scientific, or
/// the `0x` / `0o` / `0b` integer literals `strtol` accepts.
fn parse_pg_number(value: &str) -> Option<f64> {
    let value = value.trim();
    let (negative, digits) = match value.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, value.strip_prefix('+').unwrap_or(value)),
    };
    let digits = digits.replace('_', "");
    let parsed = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        u128::from_str_radix(hex, 16).ok().map(|value| value as f64)
    } else if let Some(octal) = digits
        .strip_prefix("0o")
        .or_else(|| digits.strip_prefix("0O"))
    {
        u128::from_str_radix(octal, 8)
            .ok()
            .map(|value| value as f64)
    } else if let Some(binary) = digits
        .strip_prefix("0b")
        .or_else(|| digits.strip_prefix("0B"))
    {
        u128::from_str_radix(binary, 2)
            .ok()
            .map(|value| value as f64)
    } else {
        digits.parse::<f64>().ok()
    }?;
    Some(if negative { -parsed } else { parsed })
}

/// What a statement waits to lock: the table whose queries queue behind it.
struct LockTarget {
    /// The statement's kind, as the message names it.
    kind: &'static str,
    /// The table (or other relation) locked.
    relation: PgClassOid,
    /// The index the statement is about, when it names one: a `DROP INDEX`
    /// or `REINDEX INDEX` locks the index's table.
    index: Option<PgClassOid>,
    /// The lock conflicts with `ACCESS SHARE` (it is `ACCESS EXCLUSIVE`), so
    /// even a plain `SELECT` queues behind it; otherwise only writers do.
    blocks_reads: bool,
}

impl LockTarget {
    fn new((kind, relation): (&'static str, PgClassOid), blocks_reads: bool) -> LockTarget {
        LockTarget {
            kind,
            relation,
            index: None,
            blocks_reads,
        }
    }
}

/// The first statement that takes a write-blocking lock on a relation that
/// existed when the file started: what it locks, and how strongly (each
/// lock level as PostgreSQL 19 takes it: `AlterTableGetLockLevel`,
/// `RangeVarCallbackForDropRelation`, `ReindexIndex` / `ReindexTable`,
/// `DefineIndex`, `CreateTrigger`, `CreatePolicy`, `DefineQueryRewrite`).
fn lock_target(
    catalog: &PgCatalog,
    pre_existing: &HashSet<PgClassOid>,
    node: &N,
) -> Option<LockTarget> {
    let exclusive = |target| Some(LockTarget::new(target, true));
    match node {
        N::AlterTableStmt(alter) => alter_table_lock_target(catalog, pre_existing, alter),
        // `PARTITION OF` takes ACCESS EXCLUSIVE on the partitioned table
        // (DefineRelation); a foreign key's referenced table gets SHARE ROW
        // EXCLUSIVE.
        N::CreateStmt(create) => create
            .partbound
            .is_some()
            .then(|| first_relation(catalog, pre_existing, &create.inh_relations, "CREATE TABLE"))
            .flatten()
            .and_then(exclusive)
            .or_else(|| {
                create_table_foreign_keys(create)
                    .into_iter()
                    .find_map(|relation| {
                        existing_relation(catalog, pre_existing, relation, "CREATE TABLE")
                    })
                    .map(|target| LockTarget::new(target, false))
            }),
        // A foreign partition: ACCESS EXCLUSIVE on the partitioned table.
        N::CreateForeignTableStmt(create) => create
            .base_stmt
            .partbound
            .is_some()
            .then(|| {
                first_relation(
                    catalog,
                    pre_existing,
                    &create.base_stmt.inh_relations,
                    "CREATE FOREIGN TABLE",
                )
            })
            .flatten()
            .and_then(exclusive),
        // `ALTER MATERIALIZED VIEW … DEPENDS ON EXTENSION`: ACCESS EXCLUSIVE
        // on the view (get_object_address). A trigger's or an index's takes
        // no lock that blocks writes on the table.
        N::AlterObjectDependsStmt(depends) => {
            if depends.object_type != ObjectType::ObjectMatview {
                return None;
            }
            existing_relation(
                catalog,
                pre_existing,
                depends.relation.as_ref()?,
                "ALTER MATERIALIZED VIEW",
            )
            .and_then(exclusive)
        }
        // ALTER DOMAIN checking the domain's columns: SHARE on each table.
        N::AlterDomainStmt(alter) => {
            use typedpg_pg_query::ast::AlterDomainType as D;
            let checks = match alter.subtype {
                D::AdSetNotNull | D::AdValidateConstraint => true,
                D::AdAddConstraint => matches!(
                    alter.def.as_ref(),
                    Some(N::Constraint(constraint))
                        if constraint.contype == ConstrType::ConstrNotnull
                            || (constraint.contype == ConstrType::ConstrCheck
                                && !constraint.skip_validation)
                ),
                _ => false,
            };
            if !checks {
                return None;
            }
            domain_table(catalog, pre_existing, &alter.type_name)
                .map(|(_, table)| LockTarget::new(("ALTER DOMAIN", table), false))
        }
        // SET SCHEMA: ACCESS EXCLUSIVE (AlterTableNamespace).
        N::AlterObjectSchemaStmt(alter) => {
            let kind = match alter.object_type {
                ObjectType::ObjectTable => "ALTER TABLE",
                ObjectType::ObjectMatview => "ALTER MATERIALIZED VIEW",
                ObjectType::ObjectForeignTable => "ALTER FOREIGN TABLE",
                _ => return None,
            };
            existing_relation(catalog, pre_existing, alter.relation.as_ref()?, kind)
                .and_then(exclusive)
        }
        // SHARE.
        N::IndexStmt(index) => {
            let relation = index.relation.as_ref()?;
            if index.concurrent {
                return None;
            }
            existing_relation(catalog, pre_existing, relation, "CREATE INDEX")
                .map(|target| LockTarget::new(target, false))
        }
        N::DropStmt(drop) => drop_lock_target(catalog, pre_existing, drop),
        N::TruncateStmt(truncate) => {
            first_relation(catalog, pre_existing, &truncate.relations, "TRUNCATE")
                .and_then(exclusive)
        }
        // SHARE ROW EXCLUSIVE.
        N::CreateTrigStmt(trigger) => existing_relation(
            catalog,
            pre_existing,
            trigger.relation.as_ref()?,
            "CREATE TRIGGER",
        )
        .map(|target| LockTarget::new(target, false)),
        N::CreatePolicyStmt(policy) => existing_relation(
            catalog,
            pre_existing,
            policy.table.as_ref()?,
            "CREATE POLICY",
        )
        .and_then(exclusive),
        N::AlterPolicyStmt(policy) => existing_relation(
            catalog,
            pre_existing,
            policy.table.as_ref()?,
            "ALTER POLICY",
        )
        .and_then(exclusive),
        N::RuleStmt(rule) => existing_relation(
            catalog,
            pre_existing,
            rule.relation.as_ref()?,
            "CREATE RULE",
        )
        .and_then(exclusive),
        // Renaming a table, a column or a constraint of it, or one of its
        // triggers, policies or rules: ACCESS EXCLUSIVE on the table
        // (RenameRelation, renameatt, RenameConstraint, renametrig,
        // rename_policy, RenameRewriteRule).
        N::RenameStmt(rename) => {
            let relation = rename.relation.as_ref()?;
            // `ALTER TYPE … RENAME ATTRIBUTE … CASCADE` renames the typed
            // tables' column.
            if rename.rename_type == ObjectType::ObjectAttribute {
                let class = resolve_relation(catalog, relation)?;
                if rename.behavior != DropBehavior::DropCascade
                    || class.relkind != RelKind::CompositeType
                {
                    return None;
                }
                let table = catalog
                    .lint_typed_tables(class.reltype?)
                    .into_iter()
                    .find(|table| pre_existing.contains(table))?;
                return Some(LockTarget::new(("ALTER TYPE", table), true));
            }
            // `ALTER INDEX` / `ALTER VIEW` … `RENAME` of a table renames it
            // all the same (RenameRelation).
            if matches!(
                rename.rename_type,
                ObjectType::ObjectIndex | ObjectType::ObjectView | ObjectType::ObjectSequence
            ) {
                let class = resolve_relation(catalog, relation)?;
                if !matches!(
                    class.relkind,
                    RelKind::Table
                        | RelKind::Partitioned
                        | RelKind::ForeignTable
                        | RelKind::MaterializedView
                ) {
                    return None;
                }
                return existing_relation(catalog, pre_existing, relation, "ALTER TABLE")
                    .and_then(exclusive);
            }
            let kind = match rename.rename_type {
                ObjectType::ObjectTable
                | ObjectType::ObjectColumn
                | ObjectType::ObjectTabconstraint => match rename.relation_type {
                    ObjectType::ObjectMatview => "ALTER MATERIALIZED VIEW",
                    _ => "ALTER TABLE",
                },
                ObjectType::ObjectMatview => "ALTER MATERIALIZED VIEW",
                ObjectType::ObjectForeignTable => "ALTER FOREIGN TABLE",
                ObjectType::ObjectTrigger => "ALTER TRIGGER",
                ObjectType::ObjectPolicy => "ALTER POLICY",
                ObjectType::ObjectRule => "ALTER RULE",
                _ => return None,
            };
            existing_relation(catalog, pre_existing, rename.relation.as_ref()?, kind)
                .and_then(exclusive)
        }
        N::LockStmt(lock) => {
            if lock_mode_blocks_writes(lock.mode) {
                first_relation(catalog, pre_existing, &lock.relations, "LOCK TABLE")
                    .map(|target| LockTarget::new(target, lock_mode_blocks_reads(lock.mode)))
            } else {
                None
            }
        }
        N::RefreshMatViewStmt(refresh) => {
            if refresh.concurrent {
                return None;
            }
            existing_relation(
                catalog,
                pre_existing,
                refresh.relation.as_ref()?,
                "REFRESH MATERIALIZED VIEW",
            )
            .and_then(exclusive)
        }
        N::RepackStmt(repack) => {
            // REPACK (CONCURRENTLY) holds ShareUpdateExclusiveLock until
            // its final swap.
            if option_enabled(&repack.params, "concurrently") {
                return None;
            }
            let command = if repack.command == typedpg_pg_query::ast::RepackCommand::Cluster {
                "CLUSTER"
            } else {
                "REPACK"
            };
            existing_relation(
                catalog,
                pre_existing,
                repack.relation.as_ref()?.relation.as_ref()?,
                command,
            )
            // An unpopulated materialized view is skipped, unlocked.
            .filter(|(_, relid)| !catalog.lint_matview_unpopulated(*relid))
            .and_then(exclusive)
        }
        N::VacuumStmt(vacuum) => {
            if !vacuum.is_vacuumcmd || !option_enabled(&vacuum.options, "full") {
                return None;
            }
            vacuum
                .rels
                .iter()
                .find_map(|relation| {
                    let N::VacuumRelation(relation) = relation.as_ref()? else {
                        return None;
                    };
                    existing_relation(
                        catalog,
                        pre_existing,
                        relation.relation.as_ref()?,
                        "VACUUM FULL",
                    )
                })
                .and_then(exclusive)
        }
        // SHARE on the table (and, once granted, ACCESS EXCLUSIVE on each
        // index it rebuilds).
        N::ReindexStmt(reindex) => {
            if option_enabled(&reindex.params, "concurrently") {
                return None;
            }
            let relation = reindex.relation.as_ref()?;
            if reindex.kind == typedpg_pg_query::ast::ReindexObjectType::ReindexObjectIndex {
                let (_, index) =
                    existing_relation(catalog, pre_existing, relation, "REINDEX INDEX")?;
                return index_lock_target("REINDEX INDEX", catalog, pre_existing, index, false);
            }
            existing_relation(catalog, pre_existing, relation, "REINDEX")
                .map(|target| LockTarget::new(target, false))
        }
        _ => None,
    }
}

/// The lock a statement about `index` takes on the index's table.
fn index_lock_target(
    kind: &'static str,
    catalog: &PgCatalog,
    pre_existing: &HashSet<PgClassOid>,
    index: PgClassOid,
    blocks_reads: bool,
) -> Option<LockTarget> {
    let table = catalog
        .iter_indexes()
        .find(|row| row.indexrelid == index)?
        .indrelid;
    pre_existing.contains(&table).then_some(LockTarget {
        kind,
        relation: table,
        index: Some(index),
        blocks_reads,
    })
}

fn existing_relation(
    catalog: &PgCatalog,
    pre_existing: &HashSet<PgClassOid>,
    relation: &typedpg_pg_query::ast::RangeVar,
    kind: &'static str,
) -> Option<(&'static str, PgClassOid)> {
    let class = resolve_relation(catalog, relation)?;
    pre_existing
        .contains(&class.oid)
        .then_some((kind, class.oid))
}

fn first_relation(
    catalog: &PgCatalog,
    pre_existing: &HashSet<PgClassOid>,
    nodes: &[Option<Node>],
    kind: &'static str,
) -> Option<(&'static str, PgClassOid)> {
    nodes
        .iter()
        .filter_map(|node| match node.as_ref()? {
            N::RangeVar(relation) => Some(relation),
            _ => None,
        })
        .find_map(|relation| existing_relation(catalog, pre_existing, relation, kind))
}

/// The typed tables (that existed when the file started) an `ALTER TYPE`
/// of a composite type alters: only with `CASCADE`, without which
/// PostgreSQL refuses to alter a type that has typed tables.
fn typed_tables(
    catalog: &PgCatalog,
    pre_existing: &HashSet<PgClassOid>,
    alter: &typedpg_pg_query::ast::AlterTableStmt,
) -> Vec<PgClassOid> {
    let Some(class) = alter
        .relation
        .as_ref()
        .and_then(|relation| resolve_relation(catalog, relation))
    else {
        return Vec::new();
    };
    let Some(reltype) = class
        .reltype
        .filter(|_| class.relkind == RelKind::CompositeType)
    else {
        return Vec::new();
    };
    let cascade = alter.cmds.iter().any(|command| {
        alter_command(command.as_ref())
            .is_some_and(|command| command.behavior == DropBehavior::DropCascade)
    });
    if !cascade {
        return Vec::new();
    }
    catalog
        .lint_typed_tables(reltype)
        .into_iter()
        .filter(|table| pre_existing.contains(table))
        .collect()
}

fn alter_table_lock_target(
    catalog: &PgCatalog,
    pre_existing: &HashSet<PgClassOid>,
    alter: &typedpg_pg_query::ast::AlterTableStmt,
) -> Option<LockTarget> {
    // ALTER TYPE of a composite type locks only the type, unless CASCADE
    // makes it alter its typed tables (ACCESS EXCLUSIVE on each).
    if alter
        .relation
        .as_ref()
        .and_then(|relation| resolve_relation(catalog, relation))
        .is_some_and(|class| class.relkind == RelKind::CompositeType)
    {
        return typed_tables(catalog, pre_existing, alter)
            .first()
            .map(|&table| LockTarget::new(("ALTER TYPE", table), true));
    }
    let mut strong = false;
    let mut exclusive = false;
    let mut referenced = Vec::new();
    let mut attached = Vec::new();
    for node in &alter.cmds {
        let Some(command) = alter_command(node.as_ref()) else {
            continue;
        };
        if !only_share_update_exclusive(command) {
            strong = true;
            exclusive |= !share_row_exclusive(command);
        }
        // A self-referencing foreign key a partition already has: adopting
        // it drops triggers on the (altered) referenced table.
        if let (Some(foreign_key), Some(relation)) =
            (added_foreign_key(command), alter.relation.as_ref())
            && let Some(class) = resolve_relation(catalog, relation)
            && partition_foreign_key_adopted(catalog, class.oid, foreign_key) == Some(class.oid)
        {
            exclusive = true;
        }
        if let Some(foreign_key) = added_foreign_key(command)
            && let Some(table) = foreign_key.pktable.as_ref()
        {
            referenced.push(table);
        }
        // ATTACH PARTITION takes ACCESS EXCLUSIVE on the table being
        // attached (and on a default partition, whose bound the catalog
        // does not model), while the parent only gets SHARE UPDATE
        // EXCLUSIVE. The attached table can hold rows, so it is the lock
        // worth reporting.
        if command.subtype == AlterTableType::AtAttachPartition
            && let Some(N::PartitionCmd(partition)) = command.def.as_ref()
            && let Some(name) = partition.name.as_ref()
        {
            attached.push(name);
        }
    }
    if strong
        && let Some(relation) = alter.relation.as_ref()
        && let Some(target) = existing_relation(catalog, pre_existing, relation, "ALTER TABLE")
    {
        return Some(LockTarget::new(target, exclusive));
    }
    attached
        .into_iter()
        .find_map(|relation| existing_relation(catalog, pre_existing, relation, "ALTER TABLE"))
        .map(|target| LockTarget::new(target, true))
        .or_else(|| {
            // The referenced table of a foreign key gets SHARE ROW
            // EXCLUSIVE.
            referenced
                .into_iter()
                .find_map(|relation| {
                    existing_relation(catalog, pre_existing, relation, "ALTER TABLE")
                })
                .map(|target| LockTarget::new(target, false))
        })
}

/// Whether an `ALTER TABLE` subcommand takes `SHARE ROW EXCLUSIVE`, which
/// blocks writers but not readers (`AlterTableGetLockLevel`): enabling or
/// disabling triggers, and adding a foreign key.
fn share_row_exclusive(command: &typedpg_pg_query::ast::AlterTableCmd) -> bool {
    match command.subtype {
        AlterTableType::AtEnableTrig
        | AlterTableType::AtEnableAlwaysTrig
        | AlterTableType::AtEnableReplicaTrig
        | AlterTableType::AtEnableTrigAll
        | AlterTableType::AtEnableTrigUser
        | AlterTableType::AtDisableTrig
        | AlterTableType::AtDisableTrigAll
        | AlterTableType::AtDisableTrigUser => true,
        AlterTableType::AtAddConstraint => matches!(
            command.def.as_ref(),
            Some(N::Constraint(constraint)) if constraint_is_foreign_key(constraint)
        ),
        _ => false,
    }
}

/// `LOCK TABLE` takes the mode it names. `SHARE` is the weakest mode that
/// conflicts with a writer's `ROW EXCLUSIVE`, so only it and the stronger
/// modes can block every query on the table; `ACCESS SHARE`, `ROW SHARE`,
/// `ROW EXCLUSIVE` and `SHARE UPDATE EXCLUSIVE` do not. PostgreSQL's
/// `LOCKMODE` values come from `lockdefs.h`: `AccessShareLock` is 1 and
/// `AccessExclusiveLock` 8; `LOCK TABLE` with no mode is the latter.
fn lock_mode_blocks_writes(mode: i32) -> bool {
    const SHARE: i32 = 5;
    mode == 0 || mode >= SHARE
}

/// Whether a `LOCK TABLE` mode conflicts with a reader's `ACCESS SHARE`:
/// only `ACCESS EXCLUSIVE` (8, the default) does.
fn lock_mode_blocks_reads(mode: i32) -> bool {
    const ACCESS_EXCLUSIVE: i32 = 8;
    mode == 0 || mode == ACCESS_EXCLUSIVE
}

/// Whether an `ALTER TABLE` subcommand only takes `SHARE UPDATE EXCLUSIVE`
/// on the table (PostgreSQL's `AlterTableGetLockLevel`).
fn only_share_update_exclusive(command: &typedpg_pg_query::ast::AlterTableCmd) -> bool {
    match command.subtype {
        AlterTableType::AtValidateConstraint
        | AlterTableType::AtSetStatistics
        | AlterTableType::AtSetOptions
        | AlterTableType::AtResetOptions
        | AlterTableType::AtClusterOn
        | AlterTableType::AtDropCluster
        | AlterTableType::AtAttachPartition
        | AlterTableType::AtDetachPartitionFinalize => true,
        AlterTableType::AtSetRelOptions | AlterTableType::AtResetRelOptions => {
            rel_options_are_share_update_exclusive(command)
        }
        AlterTableType::AtDetachPartition => matches!(
            command.def.as_ref(),
            Some(N::PartitionCmd(partition)) if partition.concurrent
        ),
        _ => false,
    }
}

/// Whether a `SET (storage_parameter)` / `RESET (storage_parameter)` takes
/// only `SHARE UPDATE EXCLUSIVE`. PostgreSQL picks the lock per option
/// (`AlterTableGetRelOptionsLockLevel`): every table option the analyzer
/// models is weak except `user_catalog_table`, which needs `ACCESS
/// EXCLUSIVE`.
fn rel_options_are_share_update_exclusive(command: &typedpg_pg_query::ast::AlterTableCmd) -> bool {
    let Some(N::List(list)) = command.def.as_ref() else {
        return false;
    };
    list.items.iter().all(|node| {
        !matches!(
            node.as_ref(),
            Some(N::DefElem(def)) if def.defname.eq_ignore_ascii_case("user_catalog_table")
        )
    })
}

fn added_foreign_key(
    command: &typedpg_pg_query::ast::AlterTableCmd,
) -> Option<&typedpg_pg_query::ast::Constraint> {
    match (command.subtype, command.def.as_ref()) {
        (AlterTableType::AtAddConstraint, Some(N::Constraint(constraint)))
            if constraint_is_foreign_key(constraint) =>
        {
            Some(&**constraint)
        }
        (AlterTableType::AtAddColumn, Some(N::ColumnDef(column))) => column
            .constraints
            .iter()
            .filter_map(|constraint| match constraint.as_ref()? {
                N::Constraint(constraint) if constraint_is_foreign_key(constraint) => {
                    Some(&**constraint)
                }
                _ => None,
            })
            .next(),
        _ => None,
    }
}

fn create_table_foreign_keys(
    create: &typedpg_pg_query::ast::CreateStmt,
) -> Vec<&typedpg_pg_query::ast::RangeVar> {
    let mut out = Vec::new();
    for node in create.table_elts.iter().chain(&create.constraints) {
        match node.as_ref() {
            Some(N::Constraint(constraint)) if constraint_is_foreign_key(constraint) => {
                out.extend(constraint.pktable.as_deref());
            }
            Some(N::ColumnDef(column)) => {
                for constraint in &column.constraints {
                    if let Some(N::Constraint(constraint)) = constraint.as_ref()
                        && constraint_is_foreign_key(constraint)
                    {
                        out.extend(constraint.pktable.as_deref());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn constraint_is_foreign_key(constraint: &typedpg_pg_query::ast::Constraint) -> bool {
    constraint.contype == ConstrType::ConstrForeign
}

fn drop_lock_target(
    catalog: &PgCatalog,
    pre_existing: &HashSet<PgClassOid>,
    drop: &typedpg_pg_query::ast::DropStmt,
) -> Option<LockTarget> {
    let cascade = drop.behavior == DropBehavior::DropCascade;
    match drop.remove_type {
        // A trigger, policy or rule: ACCESS EXCLUSIVE on its table
        // (RemoveTriggerById, RemovePolicyById, RemoveRewriteRuleById). The
        // object is `[schema.]table.name`.
        ObjectType::ObjectTrigger | ObjectType::ObjectPolicy | ObjectType::ObjectRule => {
            let kind = match drop.remove_type {
                ObjectType::ObjectTrigger => "DROP TRIGGER",
                ObjectType::ObjectPolicy => "DROP POLICY",
                _ => "DROP RULE",
            };
            return drop.objects.iter().find_map(|object| {
                let Some(N::List(list)) = object.as_ref() else {
                    return None;
                };
                let names: Vec<&str> = list
                    .items
                    .iter()
                    .filter_map(|n| string_node(n.as_ref()))
                    .collect();
                let (class, name) = match names.as_slice() {
                    [table, name] => (catalog.resolve_table(None, table)?, *name),
                    [schema, table, name] => (catalog.resolve_table(Some(schema), table)?, *name),
                    _ => return None,
                };
                // `IF EXISTS` naming no such object locks nothing.
                let existing = match drop.remove_type {
                    ObjectType::ObjectTrigger => catalog.lint_relation_triggers(class.oid),
                    ObjectType::ObjectPolicy => catalog.lint_relation_policies(class.oid),
                    _ => catalog.lint_relation_rules(class.oid),
                };
                if drop.missing_ok && !existing.contains(&name) {
                    return None;
                }
                pre_existing
                    .contains(&class.oid)
                    .then(|| LockTarget::new((kind, class.oid), true))
            });
        }
        // DROP SCHEMA … CASCADE drops its tables.
        ObjectType::ObjectSchema if cascade => {
            let schemas: Vec<&str> = drop
                .objects
                .iter()
                .filter_map(|object| string_node(object.as_ref()))
                .collect();
            let mut tables: Vec<&PgClass> = catalog
                .iter_classes()
                .filter(|class| {
                    matches!(
                        class.relkind,
                        RelKind::Table
                            | RelKind::Partitioned
                            | RelKind::ForeignTable
                            | RelKind::MaterializedView
                    ) && pre_existing.contains(&class.oid)
                        && catalog
                            .namespace_name(class.relnamespace)
                            .is_some_and(|name| schemas.contains(&name))
                })
                .collect();
            tables.sort_by_key(|class| class.oid);
            return tables
                .first()
                .map(|class| LockTarget::new(("DROP SCHEMA", class.oid), true));
        }
        // DROP TYPE / DOMAIN … CASCADE drops the columns of the type (and
        // the typed tables of a composite type): ACCESS EXCLUSIVE.
        ObjectType::ObjectType | ObjectType::ObjectDomain if cascade => {
            let kind = if drop.remove_type == ObjectType::ObjectType {
                "DROP TYPE"
            } else {
                "DROP DOMAIN"
            };
            return drop.objects.iter().find_map(|object| {
                let Some(N::TypeName(type_name)) = object.as_ref() else {
                    return None;
                };
                let oid = catalog.lint_resolve_type_name(type_name)?;
                let typed = catalog
                    .type_row(oid)
                    .and_then(|ty| ty.typrelid)
                    .and_then(|relid| catalog.class_row(relid))
                    .and_then(|class| class.reltype)
                    .map(|reltype| catalog.lint_typed_tables(reltype))
                    .unwrap_or_default();
                let mut tables: Vec<&PgClass> = catalog
                    .iter_classes()
                    .filter(|class| {
                        matches!(class.relkind, RelKind::Table | RelKind::Partitioned)
                            && pre_existing.contains(&class.oid)
                            && (typed.contains(&class.oid)
                                || columns(catalog, class)
                                    .iter()
                                    .any(|attribute| type_uses(catalog, attribute.atttypid, oid)))
                    })
                    .collect();
                tables.sort_by_key(|class| class.oid);
                tables
                    .first()
                    .map(|class| LockTarget::new((kind, class.oid), true))
            });
        }
        _ => {}
    }
    let (index, kind) = match drop.remove_type {
        ObjectType::ObjectTable | ObjectType::ObjectForeignTable => (false, "DROP TABLE"),
        ObjectType::ObjectMatview => (false, "DROP MATERIALIZED VIEW"),
        ObjectType::ObjectIndex if !drop.concurrent => (true, "DROP INDEX"),
        _ => return None,
    };
    for object in &drop.objects {
        let Some(class) = object_relation(catalog, object.as_ref()) else {
            continue;
        };
        if !pre_existing.contains(&class.oid) {
            continue;
        }
        // Either way the table gets ACCESS EXCLUSIVE.
        if !index {
            return Some(LockTarget::new((kind, class.oid), true));
        }
        if let Some(target) =
            index_lock_target("DROP INDEX", catalog, pre_existing, class.oid, true)
        {
            return Some(target);
        }
    }
    None
}

/// The relation a `DROP` object (a `[schema.]name` list) names.
fn object_relation<'a>(catalog: &'a PgCatalog, object: Option<&Node>) -> Option<&'a PgClass> {
    let Some(N::List(list)) = object else {
        return None;
    };
    let names: Vec<&str> = list
        .items
        .iter()
        .filter_map(|n| string_node(n.as_ref()))
        .collect();
    match names.as_slice() {
        [name] => catalog.resolve_table(None, name),
        [schema, name] => catalog.resolve_table(Some(schema), name),
        _ => None,
    }
}

fn string_node(node: Option<&Node>) -> Option<&str> {
    match node? {
        N::String(string) => Some(string.sval.as_str()),
        _ => None,
    }
}

/// Whether `options` has `name` set to a true value (a bare option counts).
fn option_enabled(options: &[Option<Node>], name: &str) -> bool {
    options.iter().any(|option| match option.as_ref() {
        Some(N::DefElem(option)) if option.defname.eq_ignore_ascii_case(name) => {
            def_boolean(option).unwrap_or(true)
        }
        _ => false,
    })
}

fn def_boolean(option: &typedpg_pg_query::ast::DefElem) -> Option<bool> {
    match option.arg.as_ref() {
        None => Some(true),
        Some(N::Integer(integer)) => Some(integer.ival != 0),
        Some(N::Boolean(boolean)) => Some(boolean.boolval),
        Some(N::String(string)) => match string.sval.to_ascii_lowercase().as_str() {
            "true" | "on" => Some(true),
            "false" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `SET NOT NULL` on `column` of `relid` scans no row: the column
/// is NOT NULL already, or the table's constraints prove it
/// (`NotNullImpliedByRelConstraints`) — a partitioned table has no rows of
/// its own — and, unless the command says `ONLY` (`recurse` false), the
/// same holds for every child, which PostgreSQL checks on its own.
fn not_null_without_scan(
    catalog: &PgCatalog,
    relid: PgClassOid,
    column: &str,
    recurse: bool,
    depth: usize,
) -> bool {
    // A NOT NULL constraint added NOT VALID sets `attnotnull` too, but SET
    // NOT NULL validates it, scanning the table.
    if let Some(attribute) = catalog
        .attributes_of(relid)
        .iter()
        .find(|attribute| attribute.attname == column && attribute.attnotnull)
        && !catalog.iter_constraints().any(|constraint| {
            constraint.conrelid == relid
                && constraint.contype == ConType::NotNull
                && !constraint.convalidated
                && constraint.conkey.contains(&attribute.attnum)
        })
    {
        return true;
    }
    let relkind = catalog.class_row(relid).map(|class| class.relkind);
    // PostgreSQL doesn't check a foreign table's rows.
    if relkind == Some(RelKind::ForeignTable) {
        return true;
    }
    let partitioned = relkind == Some(RelKind::Partitioned);
    if !partitioned && !proven_not_null(catalog, relid, column) {
        return false;
    }
    !recurse
        || depth < 32
            && catalog
                .pg_inherits()
                .iter()
                .filter(|inherits| inherits.inhparent == relid)
                .all(|inherits| {
                    not_null_without_scan(catalog, inherits.inhrelid, column, true, depth + 1)
                })
}

/// Whether a validated, enforced CHECK of `relid` proves `column` NOT NULL.
/// A `NO INHERIT` one holds on every row of the table itself (it only
/// leaves the children unchecked), so PostgreSQL uses it too.
fn proven_not_null(catalog: &PgCatalog, relid: PgClassOid, column: &str) -> bool {
    catalog.iter_constraints().any(|constraint| {
        constraint.conrelid == relid
            && constraint.contype == ConType::Check
            && constraint.convalidated
            && constraint.conenforced
            && catalog
                .check_expression(constraint.oid)
                .is_some_and(|expr| check_proves_not_null(expr, column))
    })
}

/// Whether `node` is `column IS NOT NULL`, or an AND with such a top-level
/// conjunct (other conjuncts may test anything).
fn check_proves_not_null(node: &Node, column: &str) -> bool {
    match node {
        N::BoolExpr(expr) if expr.boolop == BoolExprType::AndExpr => {
            !expr.args.is_empty()
                && expr.args.iter().any(|arg| {
                    arg.as_ref()
                        .is_some_and(|arg| check_proves_not_null(arg, column))
                })
        }
        N::NullTest(test) => {
            test.nulltesttype == NullTestType::IsNotNull
                && !test.argisrow
                && test
                    .arg
                    .as_ref()
                    .and_then(column_name)
                    .is_some_and(|name| name == column)
        }
        _ => false,
    }
}

/// The collation a column gets from `ALTER COLUMN … TYPE`: its `COLLATE`
/// clause, else the new type's default — `default` for the built-in
/// collatable types whose changes don't rewrite (a domain with a collation
/// of its own is not modeled).
fn new_collation(
    catalog: &PgCatalog,
    column: &typedpg_pg_query::ast::ColumnDef,
) -> Option<PgCollationOid> {
    match column.coll_clause.as_ref() {
        Some(clause) => {
            let names: Vec<&str> = clause
                .collname
                .iter()
                .filter_map(|node| string_node(node.as_ref()))
                .collect();
            let (schema, name) = match names.as_slice() {
                [name] => (None, *name),
                [schema, name] => (Some(*schema), *name),
                _ => return None,
            };
            catalog
                .resolve_collation(schema, name)
                .map(|collation| collation.oid)
        }
        // `default` (DEFAULT_COLLATION_OID).
        None => PgCollationOid::new(100),
    }
}

/// The key columns of the index `name` (in the table's schema) that
/// `ADD PRIMARY KEY USING INDEX` makes NOT NULL.
fn primary_key_index_columns<'a>(
    catalog: &'a PgCatalog,
    relid: PgClassOid,
    name: &str,
) -> Vec<&'a str> {
    let Some(table) = catalog.class_row(relid) else {
        return Vec::new();
    };
    let Some(index) = catalog.iter_indexes().find(|index| {
        index.indrelid == relid
            && catalog.class_row(index.indexrelid).is_some_and(|class| {
                class.relname == name && class.relnamespace == table.relnamespace
            })
    }) else {
        return Vec::new();
    };
    let keys = usize::try_from(index.indnkeyatts).unwrap_or(0);
    index
        .indkey
        .iter()
        .take(keys)
        .filter_map(|attnum| {
            catalog
                .attributes_of(relid)
                .iter()
                .find(|attribute| attribute.attnum == *attnum)
                .map(|attribute| attribute.attname.as_str())
        })
        .collect()
}

/// Whether a foreign key added to the partitioned table `relid` is, on
/// every partition with rows, an existing validated foreign key identical
/// to it, which PostgreSQL adopts instead of validating again
/// (tryAttachPartitionForeignKey).
fn adopted_by_every_partition(
    catalog: &PgCatalog,
    relid: PgClassOid,
    constraint: &typedpg_pg_query::ast::Constraint,
) -> bool {
    if !constraint_is_foreign_key(constraint)
        || catalog
            .class_row(relid)
            .is_none_or(|class| class.relkind != RelKind::Partitioned)
    {
        return false;
    }
    let Some(added) = AddedForeignKey::of(catalog, constraint) else {
        return false;
    };
    let leaves: Vec<PgClassOid> = descendants(catalog, relid)
        .into_iter()
        .filter(|leaf| {
            catalog
                .class_row(*leaf)
                .is_some_and(|class| class.relkind == RelKind::Table)
        })
        .collect();
    leaves.iter().all(|&leaf| {
        catalog.iter_constraints().any(|existing| {
            existing.conrelid == leaf
                && existing.convalidated
                && existing.conenforced
                && added.adopts(catalog, existing)
        })
    })
}

/// A foreign key an `ADD CONSTRAINT` declares, as a partition's own
/// foreign key must match it to be adopted (tryAttachPartitionForeignKey):
/// the same columns, referenced table and referenced columns, actions,
/// match type and deferrability.
struct AddedForeignKey<'a> {
    columns: Vec<&'a str>,
    referenced: PgClassOid,
    referenced_columns: Vec<i16>,
    options: LintForeignKeyOptions,
}

impl<'a> AddedForeignKey<'a> {
    fn of(catalog: &PgCatalog, constraint: &'a typedpg_pg_query::ast::Constraint) -> Option<Self> {
        let referenced = resolve_relation(catalog, constraint.pktable.as_ref()?)?.oid;
        let columns: Vec<&str> = constraint
            .fk_attrs
            .iter()
            .filter_map(|node| string_node(node.as_ref()))
            .collect();
        // No referenced columns: the referenced table's primary key.
        let referenced_columns: Vec<i16> = if constraint.pk_attrs.is_empty() {
            let index = catalog
                .iter_indexes()
                .find(|index| index.indrelid == referenced && index.indisprimary)?;
            let keys = usize::try_from(index.indnkeyatts).unwrap_or(0);
            index.indkey.iter().take(keys).copied().collect()
        } else {
            constraint
                .pk_attrs
                .iter()
                .map(|node| {
                    let name = string_node(node.as_ref())?;
                    catalog
                        .attributes_of(referenced)
                        .iter()
                        .find(|attribute| attribute.attname == name)
                        .map(|attribute| attribute.attnum)
                })
                .collect::<Option<_>>()?
        };
        (!columns.is_empty() && columns.len() == referenced_columns.len()).then(|| {
            AddedForeignKey {
                columns,
                referenced,
                referenced_columns,
                options: LintForeignKeyOptions::of(constraint),
            }
        })
    }

    /// Whether `existing` is a foreign key of its own (not inherited)
    /// identical to this one: one the added foreign key adopts.
    fn adopts(&self, catalog: &PgCatalog, existing: &typedpg_analyzer::PgConstraint) -> bool {
        existing.contype == ConType::ForeignKey
            && existing.confrelid == Some(self.referenced)
            && existing.coninhcount == 0
            && existing.confkey == self.referenced_columns
            && existing.conkey.len() == self.columns.len()
            && existing
                .conkey
                .iter()
                .zip(&self.columns)
                .all(|(attnum, name)| {
                    catalog
                        .attributes_of(existing.conrelid)
                        .iter()
                        .any(|attribute| attribute.attnum == *attnum && attribute.attname == *name)
                })
            && catalog.lint_foreign_key_options(existing.oid) == self.options
    }
}

/// The referenced table of the foreign key `constraint` adds to `relid`,
/// when a partition of `relid` has one it adopts: attaching it drops the
/// partition's own triggers on the referenced table, under ACCESS
/// EXCLUSIVE there.
fn partition_foreign_key_adopted(
    catalog: &PgCatalog,
    relid: PgClassOid,
    constraint: &typedpg_pg_query::ast::Constraint,
) -> Option<PgClassOid> {
    let added = AddedForeignKey::of(catalog, constraint)?;
    let partitions = descendants(catalog, relid);
    catalog
        .iter_constraints()
        .any(|existing| partitions.contains(&existing.conrelid) && added.adopts(catalog, existing))
        .then_some(added.referenced)
}

/// Whether `relid` has rows a scan or a rewrite reads: a plain table, or a
/// partitioned table with one below it (not a foreign table).
fn has_rows(catalog: &PgCatalog, relid: PgClassOid) -> bool {
    match catalog.class_row(relid).map(|class| class.relkind) {
        Some(RelKind::Table) => true,
        Some(RelKind::Partitioned) => descendants(catalog, relid).into_iter().any(|child| {
            catalog
                .class_row(child)
                .is_some_and(|class| class.relkind == RelKind::Table)
        }),
        _ => false,
    }
}

/// Every table below `relid` in its inheritance tree (partitions included).
fn descendants(catalog: &PgCatalog, relid: PgClassOid) -> Vec<PgClassOid> {
    let mut out = Vec::new();
    let mut stack = vec![relid];
    while let Some(parent) = stack.pop() {
        for inherits in catalog.pg_inherits() {
            if inherits.inhparent == parent && !out.contains(&inherits.inhrelid) {
                out.push(inherits.inhrelid);
                stack.push(inherits.inhrelid);
            }
        }
    }
    out
}

/// The leaf partitions below partitioned table `relid`, the tables that
/// store its rows, in OID order.
fn leaf_partitions(catalog: &PgCatalog, relid: PgClassOid) -> Vec<&PgClass> {
    let mut leaves: Vec<&PgClass> = descendants(catalog, relid)
        .into_iter()
        .filter_map(|oid| catalog.class_row(oid))
        .filter(|class| class.relkind == RelKind::Table)
        .collect();
    leaves.sort_by_key(|class| class.oid);
    leaves
}

/// `on public.m1`, or `on each partition (public.m1, public.m2)`.
fn on_tables(catalog: &PgCatalog, tables: &[&PgClass]) -> String {
    let names: Vec<String> = tables
        .iter()
        .map(|class| qualified_name(catalog, class))
        .collect();
    match names.as_slice() {
        [one] => format!("on {one}"),
        _ => format!("on each partition ({})", names.join(", ")),
    }
}

/// The help for an index a statement builds on the leaf partitions
/// `tables` of a partitioned table, which `CREATE INDEX CONCURRENTLY`
/// refuses: build `index` on each one concurrently, and `then` the
/// statement adopts them instead of building.
fn partitioned_index_help(
    catalog: &PgCatalog,
    tables: &[&PgClass],
    index: &str,
    then: &str,
) -> String {
    format!(
        "CREATE INDEX CONCURRENTLY is refused on a partitioned table: first CREATE INDEX \
         CONCURRENTLY {index} {}, in a migration whose first line is -- no-transaction; {then}",
        on_tables(catalog, tables)
    )
}

/// The help for a UNIQUE or PRIMARY KEY constraint (`kind`) whose index a
/// statement builds on the leaf partitions `tables`: a partitioned table
/// adopts a partition's index only when it backs the same constraint, and
/// `ADD CONSTRAINT … USING INDEX` is refused on the partitioned table. So
/// each partition gets its key NOT NULL without a scan (a PRIMARY KEY), a
/// unique index built concurrently and the constraint using it; `then`
/// the statement adopts them.
fn partitioned_constraint_help(
    catalog: &PgCatalog,
    tables: &[&PgClass],
    kind: &str,
    primary_key: bool,
    then: &str,
) -> String {
    let on = on_tables(catalog, tables);
    let not_null = if primary_key {
        format!(
            "first make the key columns NOT NULL without a scan {on} (ADD CONSTRAINT … CHECK \
             (column IS NOT NULL) NOT VALID, VALIDATE CONSTRAINT, SET NOT NULL, then drop the \
             CHECK); "
        )
    } else {
        String::new()
    };
    format!(
        "a partitioned table only adopts a partition's index that backs the same constraint, \
         and refuses ADD CONSTRAINT … USING INDEX: {not_null}CREATE UNIQUE INDEX CONCURRENTLY \
         on the key {on}, in a migration whose first line is -- no-transaction, and ADD \
         CONSTRAINT … {kind} USING INDEX with it; {then}"
    )
}

/// Whether `relid` has a standalone, non-partial btree index on exactly
/// the plain `columns`, in order, not attached to a partitioned index: the
/// one `CREATE INDEX … (columns)` on its partitioned table adopts.
fn has_plain_index_on(catalog: &PgCatalog, relid: PgClassOid, columns: &[&str]) -> bool {
    let attributes = catalog.attributes_of(relid);
    let Some(attnums) = columns
        .iter()
        .map(|column| {
            attributes
                .iter()
                .find(|attribute| attribute.attname == *column)
                .map(|attribute| attribute.attnum)
        })
        .collect::<Option<Vec<i16>>>()
    else {
        return false;
    };
    catalog.iter_indexes().any(|index| {
        index.indrelid == relid
            && !index.indisunique
            && keys_plain(index)
            && index.indkey == attnums
            && catalog.index_access_method(index.indexrelid) == "btree"
            && catalog.lint_index_parent(index.indexrelid).is_none()
    })
}

/// Whether `relid`'s indexes serve the foreign key `constraint`'s check:
/// one leads with plain columns of its referencing `columns` (looked up by
/// name, as a partition may number them differently) and finds the rows
/// the whole key does.
fn foreign_key_indexed(
    catalog: &PgCatalog,
    relid: PgClassOid,
    constraint: &PgConstraint,
    columns: &[&str],
) -> bool {
    let attributes = catalog.attributes_of(relid);
    let Some(attnums) = columns
        .iter()
        .map(|column| {
            attributes
                .iter()
                .find(|attribute| attribute.attname == *column)
                .map(|attribute| attribute.attnum)
        })
        .collect::<Option<Vec<i16>>>()
    else {
        return false;
    };
    let key: HashSet<i16> = attnums.iter().copied().collect();
    catalog
        .iter_indexes()
        .filter(|index| index.indrelid == relid)
        // The check looks rows up by equality: a btree serves it, and so
        // does a hash index (always on a single column).
        .filter(|index| {
            matches!(
                catalog.index_access_method(index.indexrelid),
                "btree" | "hash"
            )
        })
        .any(|index| {
            // The leading key positions that are plain columns of the
            // foreign key: the equality lookup descends through them. An
            // expression later in the key (or in an INCLUDE column) runs
            // after the lookup has found the rows, so it does not stop the
            // index from serving the check.
            let key_attributes = usize::try_from(index.indnkeyatts).unwrap_or(0);
            let leading: HashSet<i16> = index
                .indkey
                .iter()
                .take(key_attributes)
                .take_while(|attnum| key.contains(attnum))
                .copied()
                .collect();
            // The same columns, numbered as in the constraint's table.
            let leading_in_constraint: HashSet<i16> = attnums
                .iter()
                .zip(&constraint.conkey)
                .filter(|(attnum, _)| leading.contains(attnum))
                .map(|(_, &conkey)| conkey)
                .collect();
            // The lookup's equality implies each referencing column is NOT
            // NULL, so a partial index that only requires that serves it
            // too.
            !leading.is_empty()
                && index_serves_foreign_key(catalog, index, columns)
                && (leading == key
                    || leading_columns_find_one_parent(catalog, constraint, &leading_in_constraint))
        })
}

/// Whether `node` reads the column `column` (a plain or qualified
/// reference).
fn mentions_column(node: &Node, column: &str) -> bool {
    node.nodes().any(|(node, _)| match node {
        typedpg_pg_query::NodeRef::ColumnRef(reference) => reference
            .fields
            .last()
            .and_then(|field| string_node(field.as_ref()))
            .is_some_and(|name| name == column),
        _ => false,
    })
}

/// A domain named by `names` and the first table (that existed when the
/// file started) with a column of it, or of a domain over it: what an
/// `ALTER DOMAIN` that checks the columns locks and scans.
fn domain_table(
    catalog: &PgCatalog,
    pre_existing: &HashSet<PgClassOid>,
    names: &[Option<Node>],
) -> Option<(String, PgClassOid)> {
    let type_name = typedpg_pg_query::ast::TypeName {
        names: names.to_vec(),
        ..Default::default()
    };
    let domain = catalog.lint_resolve_type_name(&type_name)?;
    let row = catalog.type_row(domain)?;
    row.typbasetype?;
    let schema = catalog.namespace_name(row.typnamespace).unwrap_or("public");
    let label = QualifiedName::new(schema, &row.typname).to_string();
    let over_domain = |oid: PgTypeOid| {
        let mut current = oid;
        for _ in 0..64 {
            if current == domain {
                return true;
            }
            let Some(base) = catalog.type_row(current).and_then(|ty| ty.typbasetype) else {
                return false;
            };
            current = base;
        }
        false
    };
    let mut tables: Vec<&PgClass> = catalog
        .iter_classes()
        .filter(|class| {
            class.relkind == RelKind::Table
                && pre_existing.contains(&class.oid)
                && columns(catalog, class)
                    .iter()
                    .any(|attribute| over_domain(attribute.atttypid))
        })
        .collect();
    tables.sort_by_key(|class| class.oid);
    tables.first().map(|class| (label, class.oid))
}

/// Whether a column of type `oid` holds values of `of`: the type itself, a
/// domain over it, or an array of either.
fn type_uses(catalog: &PgCatalog, oid: PgTypeOid, of: PgTypeOid) -> bool {
    let mut current = oid;
    for _ in 0..64 {
        if current == of {
            return true;
        }
        let Some(ty) = catalog.type_row(current) else {
            return false;
        };
        current = match (ty.typbasetype, ty.typcategory, ty.typelem) {
            (Some(base), _, _) => base,
            (None, TypCategory::Array, Some(element)) => element,
            _ => return false,
        };
    }
    false
}

fn keys_plain(index: &PgIndex) -> bool {
    index.indpred.is_none() && index.indexprs.is_empty() && index.indkey.iter().all(|&key| key != 0)
}

/// Whether the referencing columns `leading`, a proper subset of `constraint`'s,
/// reference columns that are unique in the referenced table by themselves (a
/// non-partial unique index on plain columns among them). Then every row
/// matching them references one parent row, so an index leading with them
/// finds exactly the rows the whole key does: a composite key `(x,
/// tenant_id)` whose `x` references a primary key is served by an index on
/// `x`.
fn leading_columns_find_one_parent(
    catalog: &PgCatalog,
    constraint: &PgConstraint,
    leading: &HashSet<i16>,
) -> bool {
    let Some(referenced) = constraint.confrelid else {
        return false;
    };
    let referenced_columns: HashSet<i16> = constraint
        .conkey
        .iter()
        .zip(&constraint.confkey)
        .filter(|(conkey, _)| leading.contains(conkey))
        .map(|(_, &confkey)| confkey)
        .collect();
    catalog
        .iter_indexes()
        .filter(|index| index.indrelid == referenced && index.indisunique)
        .any(|index| {
            let key_attributes = usize::try_from(index.indnkeyatts).unwrap_or(0);
            index.indpred.is_none()
                && key_attributes > 0
                && index
                    .indkey
                    .iter()
                    .take(key_attributes)
                    .all(|attnum| referenced_columns.contains(attnum))
        })
}

/// Whether the foreign-key check can use `index`: it is not partial, or its
/// predicate only requires that columns among the foreign key's referencing
/// `columns` are NOT NULL. The check looks rows up with `col = $1 …`, which
/// implies exactly that.
fn index_serves_foreign_key(catalog: &PgCatalog, index: &PgIndex, columns: &[&str]) -> bool {
    if index.indpred.is_none() {
        return true;
    }
    catalog
        .index_predicate(index.indexrelid)
        .is_some_and(|predicate| not_null_and(&predicate, columns))
}

/// Whether `node` is `col IS NOT NULL`, or an AND of such tests (including
/// nested ANDs and parentheses), for columns among `columns` only.
fn not_null_and(node: &Node, columns: &[&str]) -> bool {
    match node {
        N::BoolExpr(expr) if expr.boolop == BoolExprType::AndExpr => {
            !expr.args.is_empty()
                && expr
                    .args
                    .iter()
                    .all(|arg| arg.as_ref().is_some_and(|arg| not_null_and(arg, columns)))
        }
        N::NullTest(test) => {
            test.nulltesttype == NullTestType::IsNotNull
                && !test.argisrow
                && test
                    .arg
                    .as_ref()
                    .and_then(column_name)
                    .is_some_and(|name| columns.contains(&name))
        }
        _ => false,
    }
}

/// The name a `ColumnRef` names, when it is one (a qualified reference's last
/// field, as an index predicate may spell `t.col`).
fn column_name(node: &Node) -> Option<&str> {
    let N::ColumnRef(reference) = node else {
        return None;
    };
    let (last, qualifiers) = reference.fields.split_last()?;
    if !qualifiers
        .iter()
        .all(|field| matches!(field.as_ref(), Some(N::String(_))))
    {
        return None;
    }
    match last.as_ref() {
        Some(N::String(name)) => Some(&name.sval),
        _ => None,
    }
}

/// Whether `other` covers `index`, and if so whether the two are exact
/// duplicates.
///
/// `other` covers `index` when it leads with the same key columns, in the
/// same order and with the same operator classes, collations and sort
/// orders, and `index` adds nothing: no uniqueness `other` lacks, and no
/// `INCLUDE` columns (a covering index serves index-only scans `other` may
/// not), unless the two are identical.
fn covers(
    catalog: &PgCatalog,
    orderings: &HashMap<PgClassOid, Vec<(bool, bool)>>,
    index: &PgIndex,
    other: &PgIndex,
) -> Option<bool> {
    let key_count = usize::try_from(index.indnkeyatts).unwrap_or(0);
    if !keys_plain(index) || key_count == 0 || index.indkey.len() < key_count {
        return None;
    }
    let covering = index.indkey.len() > key_count;
    let nulls_not_distinct =
        |index: &PgIndex| catalog.lint_index_nulls_not_distinct(index.indexrelid);
    let deferrable = |index: &PgIndex| catalog.lint_index_is_deferrable(index.indexrelid);
    let order = |index: &PgIndex, n: usize| -> Vec<(bool, bool)> {
        let mut order = orderings
            .get(&index.indexrelid)
            .cloned()
            .unwrap_or_default();
        order.resize(n, (false, false));
        order.truncate(n);
        order
    };
    if other.indexrelid == index.indexrelid
        || other.indrelid != index.indrelid
        || !keys_plain(other)
        || catalog.index_access_method(other.indexrelid)
            != catalog.index_access_method(index.indexrelid)
        // An immediate unique index enforces its uniqueness at each
        // statement, a deferrable one only at commit: neither replaces the
        // other.
        || deferrable(index) != deferrable(other)
    {
        return None;
    }
    let other_keys = usize::try_from(other.indnkeyatts).unwrap_or(0);
    if other_keys < key_count || other.indkey.len() < key_count {
        return None;
    }
    if index.indkey[..key_count] != other.indkey[..key_count]
        || index.indclass.get(..key_count) != other.indclass.get(..key_count)
        || index.indcollation.get(..key_count) != other.indcollation.get(..key_count)
        || order(index, key_count) != order(other, key_count)
    {
        return None;
    }
    let index_nulls = nulls_not_distinct(index);
    let other_nulls = nulls_not_distinct(other);
    if other_keys == key_count
        && other.indkey == index.indkey
        && other.indisunique == index.indisunique
        && other_nulls == index_nulls
    {
        return Some(true);
    }
    if index.indisunique || covering {
        // A unique NULLS DISTINCT index adds nothing over a unique NULLS NOT
        // DISTINCT index on the same columns: the latter enforces strictly
        // more (it also rejects duplicate NULLs) and serves the same
        // equality lookups. The reverse is not true.
        return (!covering
            && index.indisunique
            && other.indisunique
            && other_keys == key_count
            && other.indkey == index.indkey
            && !index_nulls
            && other_nulls)
            .then_some(false);
    }
    Some(false)
}

/// `stmt`'s key columns' order: `(descending, nulls first)` each, nulls
/// first by default exactly when descending, as PostgreSQL's.
fn key_order(stmt: &typedpg_pg_query::ast::IndexStmt) -> Vec<(bool, bool)> {
    stmt.index_params
        .iter()
        .map(|param| match param.as_ref() {
            Some(N::IndexElem(elem)) => {
                let descending = elem.ordering == SortByDir::SortbyDesc;
                let nulls_first = match elem.nulls_ordering {
                    SortByNulls::SortbyNullsFirst => true,
                    SortByNulls::SortbyNullsLast => false,
                    _ => descending,
                };
                (descending, nulls_first)
            }
            _ => (false, false),
        })
        .collect()
}

/// Whether a DEFAULT is volatile as ATExecAddColumn sees it, after the
/// simple SQL functions it calls are inlined.
fn volatile(catalog: &PgCatalog, node: Option<&Node>) -> bool {
    node.is_some_and(|node| catalog.expression_is_volatile(node))
}

fn comments(sql: &str) -> Vec<Comment> {
    let Ok(scanned) = typedpg_pg_query::scan(sql) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for token in &scanned.tokens {
        if !matches!(
            token.token,
            typedpg_pg_query::ast::Token::SqlComment | typedpg_pg_query::ast::Token::CComment
        ) {
            continue;
        }
        let (Ok(start), Ok(end)) = (usize::try_from(token.start), usize::try_from(token.end))
        else {
            continue;
        };
        let kind = match allow_comment(&sql[start..end]) {
            AllowComment::None => continue,
            AllowComment::Allow(names) => CommentKind::Allow(names),
            AllowComment::Malformed => CommentKind::Malformed,
        };
        out.push(Comment { start, end, kind });
    }
    out
}

fn qualified_name(catalog: &PgCatalog, class: &typedpg_analyzer::PgClass) -> String {
    let schema = catalog
        .namespace_name(class.relnamespace)
        .unwrap_or("public");
    QualifiedName::new(schema, &class.relname).to_string()
}

/// The help of a default partition's scan for a new partition: a
/// validated CHECK on the default that excludes the new bound skips it.
fn default_help(default_name: &str) -> String {
    format!(
        "first add a CHECK constraint on {default_name} that excludes the new partition's bound \
         (NOT VALID, then VALIDATE CONSTRAINT in an earlier migration): PostgreSQL then skips \
         the scan; or keep the default partition small, moving rows out of it before adding \
         partitions for them"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use typedpg_core::config::{LintConfig, LintLevel};

    const BASE: &str = r#"
        CREATE TABLE users (id integer PRIMARY KEY, email text);
        CREATE TABLE posts (id integer PRIMARY KEY, author_id integer);
        CREATE TABLE pairs (a integer, b integer, PRIMARY KEY (a, b));
        CREATE INDEX users_email_idx ON users (email);
        ALTER TABLE users ADD CONSTRAINT users_email_nn CHECK (email IS NOT NULL) NOT VALID;
    "#;

    fn lint(
        files: &[(&str, &str, MigrationLint)],
        use_transaction: bool,
        options: &LintOptions,
    ) -> Vec<MigrationFinding> {
        let files: Vec<MigrationFile> = files
            .iter()
            .map(|(path, sql, lint)| MigrationFile {
                path: (*path).to_owned(),
                sql: (*sql).to_owned(),
                lint: *lint,
            })
            .collect();
        lint_migrations(&files, use_transaction, options)
            .unwrap()
            .findings
    }

    fn second(sql: &str) -> Vec<MigrationFinding> {
        second_with(sql, true, &LintOptions::default())
    }

    fn second_with(
        sql: &str,
        use_transaction: bool,
        options: &LintOptions,
    ) -> Vec<MigrationFinding> {
        lint(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                ("002_change.sql", sql, MigrationLint::All),
            ],
            use_transaction,
            options,
        )
    }

    fn opinion_options(rules: &[Rule]) -> LintOptions {
        let mut config = LintConfig::default();
        for rule in rules {
            config
                .levels
                .insert(rule.name().to_owned(), LintLevel::Info);
        }
        LintOptions::from_config(&config)
    }

    fn only(findings: &[MigrationFinding], rule: Rule) -> Vec<MigrationFinding> {
        findings
            .iter()
            .filter(|finding| finding.finding.rule == rule)
            .cloned()
            .collect()
    }

    // ── fk_type_mismatch ───────────────────────────────────────────────────

    #[test]
    fn fk_type_mismatch_reports_differing_base_types() {
        let findings = second(
            "ALTER TABLE posts ALTER COLUMN author_id TYPE bigint;
             ALTER TABLE posts ADD CONSTRAINT posts_author_fk
                 FOREIGN KEY (author_id) REFERENCES users (id);",
        );
        let found = only(&findings, Rule::FkTypeMismatch);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            found[0].finding.message,
            "foreign key posts_author_fk compares public.posts.author_id (int8) with \
             public.users.id (int4)"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some("give author_id the type int4, so the join compares without a cast")
        );
    }

    #[test]
    fn fk_type_mismatch_resolves_domains_and_ignores_typmod() {
        let findings = lint(
            &[(
                "001_base.sql",
                "CREATE DOMAIN big_id AS bigint;
                     CREATE TABLE parents (id bigint PRIMARY KEY);
                     CREATE TABLE children (id big_id);
                     ALTER TABLE children ADD CONSTRAINT children_fk
                         FOREIGN KEY (id) REFERENCES parents (id);",
                MigrationLint::All,
            )],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::FkTypeMismatch).is_empty(),
            "{findings:?}"
        );

        let findings = lint(
            &[(
                "001_base.sql",
                "CREATE TABLE parents (code varchar(10) PRIMARY KEY);
                     CREATE TABLE children (code varchar(20));
                     ALTER TABLE children ADD CONSTRAINT children_fk
                         FOREIGN KEY (code) REFERENCES parents (code);",
                MigrationLint::All,
            )],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::FkTypeMismatch).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn fk_type_mismatch_reports_text_against_varchar() {
        let findings = lint(
            &[(
                "001_base.sql",
                "CREATE TABLE parents (code varchar(10) PRIMARY KEY);
                     CREATE TABLE children (code text);
                     ALTER TABLE children ADD CONSTRAINT children_fk
                         FOREIGN KEY (code) REFERENCES parents (code);",
                MigrationLint::All,
            )],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::FkTypeMismatch);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert!(found[0].finding.message.contains("(text)"));
        assert!(found[0].finding.message.contains("(varchar)"));
    }

    // ── lock_without_timeout ───────────────────────────────────────────────

    #[test]
    fn lock_without_timeout_reports_the_first_blocking_statement() {
        let text = "ALTER TABLE users ADD COLUMN nickname text;";
        let findings = second(text);
        let found = only(&findings, Rule::LockWithoutTimeout);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            found[0].finding.message,
            "ALTER TABLE waits for a lock on public.users with no lock_timeout: queued behind \
             a long transaction, it blocks every query on the table"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some("start the migration with SET LOCAL lock_timeout = '5s' and retry on timeout")
        );
        assert_eq!(
            &text[found[0].finding.span.clone()],
            "ALTER TABLE users ADD COLUMN nickname text"
        );
    }

    #[test]
    fn lock_without_timeout_ignores_tables_created_in_the_same_file() {
        let findings = lint(
            &[(
                "001_all.sql",
                &format!("{BASE}\nALTER TABLE users ADD COLUMN nickname text;"),
                MigrationLint::All,
            )],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::LockWithoutTimeout).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn lock_without_timeout_reads_set_lock_timeout() {
        for sql in [
            "SET LOCAL lock_timeout = '3s';
             ALTER TABLE users ADD COLUMN nickname text;",
            "SET lock_timeout TO 5000;
             ALTER TABLE users ADD COLUMN nickname text;",
            "SET SESSION lock_timeout = '3s';
             ALTER TABLE users ADD COLUMN nickname text;",
            // `set_config` sets the same GUC as `SET` (and its third
            // argument as `SET LOCAL` does).
            "SELECT set_config('lock_timeout', '3s', false);
             ALTER TABLE users ADD COLUMN nickname text;",
            "SELECT pg_catalog.set_config('lock_timeout', '3s', true);
             ALTER TABLE users ADD COLUMN nickname text;",
            "SELECT set_config('lock_timeout'::text, '3s'::text, false);
             ALTER TABLE users ADD COLUMN nickname text;",
        ] {
            let findings = second(sql);
            assert!(
                only(&findings, Rule::LockWithoutTimeout).is_empty(),
                "{sql}: {findings:?}"
            );
        }
        // A zero value disables the timeout, and a call whose arguments are
        // not constants is not trusted.
        for sql in [
            "SELECT set_config('lock_timeout', '0', false);
             ALTER TABLE users ADD COLUMN nickname text;",
            "SELECT set_config('lock_timeout', 0::text, true);
             ALTER TABLE users ADD COLUMN nickname text;",
            "SELECT set_config('lock_timeout', random()::text, false);
             ALTER TABLE users ADD COLUMN nickname text;",
            "SELECT set_config('lock_timeout', '3s', false) WHERE false;
             ALTER TABLE users ADD COLUMN nickname text;",
        ] {
            let findings = second(sql);
            assert_eq!(
                only(&findings, Rule::LockWithoutTimeout).len(),
                1,
                "{sql}: {findings:?}"
            );
        }
        for sql in [
            "SET lock_timeout = 0;
             ALTER TABLE users ADD COLUMN nickname text;",
            "SET lock_timeout = '0';
             ALTER TABLE users ADD COLUMN nickname text;",
            "SET lock_timeout = DEFAULT;
             ALTER TABLE users ADD COLUMN nickname text;",
            "SET SESSION lock_timeout = 0;
             ALTER TABLE users ADD COLUMN nickname text;",
            "RESET lock_timeout;
             ALTER TABLE users ADD COLUMN nickname text;",
            "RESET ALL;
             ALTER TABLE users ADD COLUMN nickname text;",
            "SET lock_timeout = '3s';
             RESET ALL;
             ALTER TABLE users ADD COLUMN nickname text;",
            "SET lock_timeout = '3s';
             SET lock_timeout TO DEFAULT;
             ALTER TABLE users ADD COLUMN nickname text;",
        ] {
            let findings = second(sql);
            assert_eq!(
                only(&findings, Rule::LockWithoutTimeout).len(),
                1,
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn lock_without_timeout_ignores_set_local_outside_a_transaction() {
        let sql = "SET LOCAL lock_timeout = '3s';
                   ALTER TABLE users ADD COLUMN nickname text;";
        for findings in [
            second_with(sql, false, &LintOptions::default()),
            second_with(
                &format!("-- no-transaction\n{sql}"),
                true,
                &LintOptions::default(),
            ),
        ] {
            assert_eq!(
                only(&findings, Rule::LockWithoutTimeout).len(),
                1,
                "{findings:?}"
            );
        }
    }

    #[test]
    fn lock_without_timeout_tracks_an_explicit_transaction() {
        // An explicit transaction lets SET LOCAL / set_config(…, true) hold
        // until its end, even in a -- no-transaction file.
        for sql in [
            "BEGIN;
             SET LOCAL lock_timeout = '3s';
             ALTER TABLE users ADD COLUMN nickname text;
             COMMIT;",
            "BEGIN;
             SELECT set_config('lock_timeout', '3s', true);
             ALTER TABLE users ADD COLUMN nickname text;
             COMMIT;",
            "START TRANSACTION;
             SET LOCAL lock_timeout = '3s';
             ALTER TABLE users ADD COLUMN nickname text;
             END;",
        ] {
            for use_transaction in [false, true] {
                let findings = second_with(
                    &format!("-- no-transaction\n{sql}"),
                    use_transaction,
                    &LintOptions::default(),
                );
                assert!(
                    only(&findings, Rule::LockWithoutTimeout).is_empty(),
                    "{sql}: {findings:?}"
                );
            }
        }

        // After COMMIT the LOCAL value is gone: the next statement has no
        // timeout again. A session SET, by contrast, survives.
        let findings = second_with(
            "-- no-transaction
             BEGIN;
             SET LOCAL lock_timeout = '3s';
             COMMIT;
             ALTER TABLE users ADD COLUMN nickname text;",
            false,
            &LintOptions::default(),
        );
        assert_eq!(
            only(&findings, Rule::LockWithoutTimeout).len(),
            1,
            "{findings:?}"
        );
        let findings = second_with(
            "-- no-transaction
             BEGIN;
             SET lock_timeout = '3s';
             COMMIT;
             ALTER TABLE users ADD COLUMN nickname text;",
            false,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::LockWithoutTimeout).is_empty(),
            "{findings:?}"
        );
        // A LOCAL zero overrides the session value inside the transaction.
        let findings = second_with(
            "-- no-transaction
             SET lock_timeout = '3s';
             BEGIN;
             SET LOCAL lock_timeout = 0;
             ALTER TABLE users ADD COLUMN nickname text;
             COMMIT;",
            false,
            &LintOptions::default(),
        );
        assert_eq!(
            only(&findings, Rule::LockWithoutTimeout).len(),
            1,
            "{findings:?}"
        );
    }

    #[test]
    fn lock_without_timeout_tracks_savepoints_and_rollbacks() {
        // `-- no-transaction`: the explicit `BEGIN` and its savepoints are
        // the only transaction state.
        let reported = [
            // ROLLBACK TO restores the savepoint: the SET LOCAL after it is
            // gone.
            "BEGIN; SAVEPOINT s; SET LOCAL lock_timeout = '3s'; ROLLBACK TO s; \
             ALTER TABLE users ADD COLUMN nickname text; COMMIT;",
            // A session SET is rolled back with the transaction.
            "BEGIN; SET lock_timeout = '3s'; ROLLBACK; \
             ALTER TABLE users ADD COLUMN nickname text;",
            // ROLLBACK TO also undoes a session SET made after the savepoint.
            "BEGIN; SAVEPOINT s; SET lock_timeout = '3s'; ROLLBACK TO s; \
             ALTER TABLE users ADD COLUMN nickname text; COMMIT;",
            // A full ROLLBACK restores the state from BEGIN even after a
            // RELEASE kept the session value for the statement inside.
            "BEGIN; SAVEPOINT s; SET lock_timeout = '3s'; RELEASE s; ROLLBACK; \
             ALTER TABLE users ADD COLUMN nickname text;",
            // Nested savepoints restore the requested one.
            "BEGIN; SAVEPOINT a; SET LOCAL lock_timeout = '3s'; SAVEPOINT b; \
             ROLLBACK TO a; ALTER TABLE users ADD COLUMN nickname text; COMMIT;",
            // ROLLBACK AND CHAIN starts a new transaction from the rolled
            // back state.
            "BEGIN; SET lock_timeout = '3s'; ROLLBACK AND CHAIN; \
             ALTER TABLE users ADD COLUMN nickname text; ROLLBACK;",
        ];
        for sql in reported {
            let findings = second_with(
                &format!("-- no-transaction\n{sql}"),
                false,
                &LintOptions::default(),
            );
            assert_eq!(
                only(&findings, Rule::LockWithoutTimeout).len(),
                1,
                "{sql}: {findings:?}"
            );
        }
        let not_reported = [
            // COMMIT keeps the session value.
            "BEGIN; SET lock_timeout = '3s'; COMMIT; \
             ALTER TABLE users ADD COLUMN nickname text;",
            // RELEASE keeps the changes the savepoint saw.
            "BEGIN; SAVEPOINT s; SET LOCAL lock_timeout = '3s'; RELEASE s; \
             ALTER TABLE users ADD COLUMN nickname text; COMMIT;",
            // COMMIT AND CHAIN keeps the session value in the new
            // transaction.
            "BEGIN; SET lock_timeout = '3s'; COMMIT AND CHAIN; \
             ALTER TABLE users ADD COLUMN nickname text; ROLLBACK;",
        ];
        for sql in not_reported {
            let findings = second_with(
                &format!("-- no-transaction\n{sql}"),
                false,
                &LintOptions::default(),
            );
            assert!(
                only(&findings, Rule::LockWithoutTimeout).is_empty(),
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn lock_without_timeout_evaluates_set_config_values_strictly() {
        // NULL resets the setting to its default (0, disabled).
        let reported = [
            "SELECT set_config('lock_timeout', NULL, false);
             ALTER TABLE users ADD COLUMN nickname text;",
            // An unresolved value clears an earlier proof.
            "SET lock_timeout = '3s';
             SELECT set_config('lock_timeout', random()::text, false);
             ALTER TABLE users ADD COLUMN nickname text;",
            // A cast chain is evaluated: this one is '0'.
            "SELECT set_config('lock_timeout', '0.4'::numeric::integer::text, false);
             ALTER TABLE users ADD COLUMN nickname text;",
            // Only a ::text cast of a string literal is trusted.
            "SELECT set_config('lock_timeout', '3s'::varchar, false);
             ALTER TABLE users ADD COLUMN nickname text;",
            // PostgreSQL rounds to whole milliseconds: 0.4ms and 0.5ms are
            // 0 (disabled), 0.6ms is 1ms.
            "SELECT set_config('lock_timeout', '0.4ms', false);
             ALTER TABLE users ADD COLUMN nickname text;",
            "SELECT set_config('lock_timeout', '0.5ms', false);
             ALTER TABLE users ADD COLUMN nickname text;",
            "SET lock_timeout = 0.4;
             ALTER TABLE users ADD COLUMN nickname text;",
        ];
        for sql in reported {
            let findings = second(sql);
            assert_eq!(
                only(&findings, Rule::LockWithoutTimeout).len(),
                1,
                "{sql}: {findings:?}"
            );
        }
        for sql in [
            "SELECT set_config('lock_timeout', '0.6ms', false);
             ALTER TABLE users ADD COLUMN nickname text;",
            "SELECT set_config('lock_timeout', '3s'::text, false);
             ALTER TABLE users ADD COLUMN nickname text;",
            "SELECT pg_catalog.set_config('lock_timeout', '3s', false);
             ALTER TABLE users ADD COLUMN nickname text;",
        ] {
            let findings = second(sql);
            assert!(
                only(&findings, Rule::LockWithoutTimeout).is_empty(),
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn lock_without_timeout_does_not_trust_a_shadowed_set_config() {
        let findings = second(
            "CREATE FUNCTION public.set_config(text, text, boolean) RETURNS text
                 LANGUAGE sql AS 'SELECT $2';
             SET search_path = public, pg_catalog;
             SELECT set_config('lock_timeout', '3s', false);
             ALTER TABLE users ADD COLUMN nickname text;",
        );
        assert_eq!(
            only(&findings, Rule::LockWithoutTimeout).len(),
            1,
            "{findings:?}"
        );
    }

    #[test]
    fn lock_without_timeout_reports_at_most_once_per_file() {
        let text = "ALTER TABLE users ADD COLUMN first text;
                    ALTER TABLE users ADD COLUMN second text;";
        let found = only(&second(text), Rule::LockWithoutTimeout);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            &text[found[0].finding.span.clone()],
            "ALTER TABLE users ADD COLUMN first text"
        );
    }

    #[test]
    fn lock_without_timeout_handles_create_table_foreign_keys() {
        let findings = second(
            "CREATE TABLE new_posts (
                 id integer PRIMARY KEY,
                 author_id integer REFERENCES users (id)
             );",
        );
        let found = only(&findings, Rule::LockWithoutTimeout);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert!(
            found[0]
                .finding
                .message
                .starts_with("CREATE TABLE waits for a lock on public.users"),
            "{found:?}"
        );
    }

    #[test]
    fn lock_without_timeout_ignores_share_update_exclusive_subcommands() {
        for sql in [
            "ALTER TABLE users VALIDATE CONSTRAINT users_email_nn;",
            "ALTER TABLE users ALTER COLUMN email SET STATISTICS 100;",
            "ALTER TABLE users ALTER COLUMN email SET (n_distinct = 100);",
            "ALTER TABLE users ALTER COLUMN email RESET (n_distinct);",
            "ALTER TABLE users CLUSTER ON users_email_idx;",
            "ALTER TABLE users SET WITHOUT CLUSTER;",
            "ALTER TABLE users SET (fillfactor = 70);",
            "ALTER TABLE users RESET (fillfactor);",
        ] {
            let findings = second(sql);
            assert!(
                only(&findings, Rule::LockWithoutTimeout).is_empty(),
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn lock_without_timeout_reports_access_exclusive_storage_options() {
        let findings = second("ALTER TABLE users SET (user_catalog_table = true);");
        assert_eq!(
            only(&findings, Rule::LockWithoutTimeout).len(),
            1,
            "{findings:?}"
        );
    }

    #[test]
    fn lock_without_timeout_honors_the_lock_table_mode() {
        for mode in [
            "ACCESS SHARE",
            "ROW SHARE",
            "ROW EXCLUSIVE",
            "SHARE UPDATE EXCLUSIVE",
        ] {
            let sql = format!("LOCK TABLE users IN {mode} MODE;");
            let findings = second(&sql);
            assert!(
                only(&findings, Rule::LockWithoutTimeout).is_empty(),
                "{sql}: {findings:?}"
            );
        }
        for mode in [
            "SHARE",
            "SHARE ROW EXCLUSIVE",
            "EXCLUSIVE",
            "ACCESS EXCLUSIVE",
        ] {
            let sql = format!("LOCK TABLE users IN {mode} MODE;");
            let findings = second(&sql);
            let found = only(&findings, Rule::LockWithoutTimeout);
            assert_eq!(found.len(), 1, "{sql}: {findings:?}");
            assert!(
                found[0]
                    .finding
                    .message
                    .starts_with("LOCK TABLE waits for a lock on public.users"),
                "{sql}: {found:?}"
            );
        }
    }

    const PARTITIONED: &str = r#"
        CREATE TABLE measurements (id integer, at timestamp) PARTITION BY RANGE (id);
        CREATE TABLE measurements_1 PARTITION OF measurements FOR VALUES FROM (0) TO (100);
        CREATE TABLE measurements_new (id integer, at timestamp);
    "#;

    #[test]
    fn lock_without_timeout_reports_an_attached_partition() {
        let text = "ALTER TABLE measurements ATTACH PARTITION measurements_new \
                    FOR VALUES FROM (100) TO (200);";
        let findings = lint(
            &[
                ("001_base.sql", PARTITIONED, MigrationLint::All),
                ("002_attach.sql", text, MigrationLint::All),
            ],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::LockWithoutTimeout);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            found[0].finding.message,
            "ALTER TABLE waits for a lock on public.measurements_new with no lock_timeout: \
             queued behind a long transaction, it blocks every query on the table"
        );
        assert_eq!(
            &text[found[0].finding.span.clone()],
            "ALTER TABLE measurements ATTACH PARTITION measurements_new \
             FOR VALUES FROM (100) TO (200)"
        );
    }

    #[test]
    fn lock_without_timeout_reports_a_detached_partition() {
        let text = "ALTER TABLE measurements DETACH PARTITION measurements_1;";
        let findings = lint(
            &[
                ("001_base.sql", PARTITIONED, MigrationLint::All),
                ("002_detach.sql", text, MigrationLint::All),
            ],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::LockWithoutTimeout);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            found[0].finding.message,
            "ALTER TABLE waits for a lock on public.measurements with no lock_timeout: \
             queued behind a long transaction, it blocks every query on the table"
        );
    }

    #[test]
    fn lock_without_timeout_ignores_a_concurrent_detach() {
        let findings = lint(
            &[
                ("001_base.sql", PARTITIONED, MigrationLint::All),
                (
                    "002_detach.sql",
                    "ALTER TABLE measurements DETACH PARTITION measurements_1 CONCURRENTLY;",
                    MigrationLint::All,
                ),
            ],
            false,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::LockWithoutTimeout).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn lock_without_timeout_ignores_a_detach_finalize() {
        let parsed = typedpg_pg_query::parse(
            "ALTER TABLE measurements DETACH PARTITION measurements_1 FINALIZE",
        )
        .unwrap();
        let node = parsed.tree.stmts[0].stmt.as_ref().unwrap();
        let N::AlterTableStmt(alter) = node else {
            panic!("expected ALTER TABLE");
        };
        let command = alter
            .cmds
            .first()
            .and_then(|n| alter_command(n.as_ref()))
            .unwrap();
        assert!(only_share_update_exclusive(command), "{command:?}");
    }

    #[test]
    fn lock_without_timeout_reports_the_statement_kind() {
        for (sql, kind) in [
            ("DROP TABLE posts;", "DROP TABLE"),
            ("DROP INDEX users_email_idx;", "DROP INDEX"),
            ("TRUNCATE users;", "TRUNCATE"),
            ("ALTER TABLE users RENAME TO accounts;", "ALTER TABLE"),
            ("LOCK TABLE users;", "LOCK TABLE"),
            ("CLUSTER users USING users_email_idx;", "CLUSTER"),
            ("VACUUM FULL users;", "VACUUM FULL"),
            ("REINDEX TABLE users;", "REINDEX"),
        ] {
            let findings = if sql.starts_with("VACUUM") {
                second_with(sql, false, &LintOptions::default())
            } else {
                second(sql)
            };
            let found = only(&findings, Rule::LockWithoutTimeout);
            assert_eq!(found.len(), 1, "{sql}: {findings:?}");
            assert!(
                found[0]
                    .finding
                    .message
                    .starts_with(&format!("{kind} waits for a lock")),
                "{sql}: {found:?}"
            );
        }
    }

    #[test]
    fn lock_without_timeout_names_the_table_and_what_queues_behind_it() {
        let reads = "queued behind a long transaction, it blocks every query on the table";
        let writes = "queued behind a long transaction, it blocks every write to the table";
        for (sql, message) in [
            // DROP INDEX locks its table ACCESS EXCLUSIVE.
            (
                "DROP INDEX users_email_idx;",
                format!(
                    "DROP INDEX waits for a lock on public.users (the table of \
                     public.users_email_idx) with no lock_timeout: {reads}"
                ),
            ),
            // REINDEX INDEX waits for SHARE on the table.
            (
                "REINDEX INDEX users_email_idx;",
                format!(
                    "REINDEX INDEX waits for a lock on public.users (the table of \
                     public.users_email_idx) with no lock_timeout: {writes}"
                ),
            ),
            (
                "REINDEX TABLE users;",
                format!("REINDEX waits for a lock on public.users with no lock_timeout: {writes}"),
            ),
            (
                "CREATE INDEX users_id_email_idx ON users (id, email);",
                format!(
                    "CREATE INDEX waits for a lock on public.users with no lock_timeout: {writes}"
                ),
            ),
            (
                "CREATE TRIGGER t BEFORE UPDATE ON users FOR EACH ROW EXECUTE FUNCTION \
                 suppress_redundant_updates_trigger();",
                format!(
                    "CREATE TRIGGER waits for a lock on public.users with no lock_timeout: {writes}"
                ),
            ),
            (
                "ALTER TABLE users DISABLE TRIGGER ALL;",
                format!(
                    "ALTER TABLE waits for a lock on public.users with no lock_timeout: {writes}"
                ),
            ),
            (
                "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) \
                 REFERENCES users (id) NOT VALID;",
                format!(
                    "ALTER TABLE waits for a lock on public.posts with no lock_timeout: {writes}"
                ),
            ),
            // One ACCESS EXCLUSIVE subcommand makes the whole statement's.
            (
                "ALTER TABLE users DISABLE TRIGGER ALL, ADD COLUMN nickname text;",
                format!(
                    "ALTER TABLE waits for a lock on public.users with no lock_timeout: {reads}"
                ),
            ),
            (
                "LOCK TABLE users IN EXCLUSIVE MODE;",
                format!(
                    "LOCK TABLE waits for a lock on public.users with no lock_timeout: {writes}"
                ),
            ),
            (
                "LOCK TABLE users;",
                format!(
                    "LOCK TABLE waits for a lock on public.users with no lock_timeout: {reads}"
                ),
            ),
            (
                "TRUNCATE users;",
                format!("TRUNCATE waits for a lock on public.users with no lock_timeout: {reads}"),
            ),
        ] {
            let findings = second(sql);
            let found = only(&findings, Rule::LockWithoutTimeout);
            assert_eq!(found.len(), 1, "{sql}: {findings:?}");
            assert_eq!(found[0].finding.message, message, "{sql}");
        }
    }

    #[test]
    fn redundant_index_reports_every_redundant_index_in_one_run() {
        let messages = |sql: &str| -> Vec<String> {
            let findings = lint(
                &[("001_all.sql", sql, MigrationLint::All)],
                true,
                &LintOptions::default(),
            );
            only(&findings, Rule::RedundantIndex)
                .iter()
                .map(|found| found.finding.message.clone())
                .collect()
        };
        // Both `(email)` indexes go, and each names the index that stays.
        assert_eq!(
            messages(
                "CREATE TABLE users (id integer PRIMARY KEY, email text, name text);
                 CREATE INDEX users_email_a ON users (email);
                 CREATE INDEX users_email_b ON users (email);
                 CREATE INDEX users_email_name ON users (email, name);"
            ),
            [
                "index users_email_a is redundant with users_email_name",
                "index users_email_b is redundant with users_email_name",
            ]
        );
        // A chain: each one's survivor is the widest index.
        assert_eq!(
            messages(
                "CREATE TABLE t (a integer, b integer, c integer);
                 CREATE INDEX t_a ON t (a);
                 CREATE INDEX t_ab ON t (a, b);
                 CREATE INDEX t_abc ON t (a, b, c);"
            ),
            [
                "index t_a is redundant with t_abc",
                "index t_ab is redundant with t_abc",
            ]
        );
        // Without a wider index, only the later duplicate goes.
        assert_eq!(
            messages(
                "CREATE TABLE users (id integer PRIMARY KEY, email text);
                 CREATE INDEX users_email_a ON users (email);
                 CREATE INDEX users_email_b ON users (email);"
            ),
            ["index users_email_b is redundant with users_email_a"]
        );
        // A unique index stays (it enforces something); the plain ones it
        // covers name it.
        assert_eq!(
            messages(
                "CREATE TABLE users (id integer PRIMARY KEY, email text, name text);
                 CREATE INDEX users_email_a ON users (email);
                 CREATE INDEX users_email_b ON users (email);
                 CREATE UNIQUE INDEX users_email_name ON users (email, name);"
            ),
            [
                "index users_email_a is redundant with users_email_name",
                "index users_email_b is redundant with users_email_name",
            ]
        );
    }

    #[test]
    fn create_index_blocking_says_add_constraint_blocks_reads_too() {
        let findings = second("ALTER TABLE users ADD CONSTRAINT users_email_key UNIQUE (email);");
        let found = only(&findings, Rule::CreateIndexBlocking);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            found[0].finding.message,
            "adding the constraint builds its index under an ACCESS EXCLUSIVE lock, blocking \
             reads and writes on public.users for the whole build"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some(
                "CREATE UNIQUE INDEX CONCURRENTLY first (in a migration whose first line is \
                 -- no-transaction), then ADD CONSTRAINT … UNIQUE / PRIMARY KEY USING INDEX, \
                 which only takes the lock briefly"
            )
        );
        // An exclusion constraint can't adopt a concurrently built index.
        let findings = second(
            "ALTER TABLE users ADD CONSTRAINT users_id_excl EXCLUDE USING btree (id WITH =);",
        );
        let found = only(&findings, Rule::CreateIndexBlocking);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some(
                "an EXCLUDE constraint can't adopt an index built CONCURRENTLY: add it while \
                 the table is small, or when the table can be locked for the whole build"
            )
        );
    }

    #[test]
    fn lock_without_timeout_ignores_concurrent_operations() {
        let findings = lint(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_change.sql",
                    "CREATE INDEX CONCURRENTLY users_email_concurrent_idx ON users (email);",
                    MigrationLint::All,
                ),
            ],
            false,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::LockWithoutTimeout).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn lock_without_timeout_help_depends_on_the_transaction() {
        let sql = "ALTER TABLE users ADD COLUMN nickname text;";
        let inside = second(sql);
        assert_eq!(
            only(&inside, Rule::LockWithoutTimeout)[0]
                .finding
                .help
                .as_deref(),
            Some("start the migration with SET LOCAL lock_timeout = '5s' and retry on timeout")
        );

        let outside = second_with(sql, false, &LintOptions::default());
        assert_eq!(
            only(&outside, Rule::LockWithoutTimeout)[0]
                .finding
                .help
                .as_deref(),
            Some("start the migration with SET lock_timeout = '5s' and retry on timeout")
        );

        let marker = second_with(
            &format!("-- no-transaction\n{sql}"),
            true,
            &LintOptions::default(),
        );
        assert_eq!(
            only(&marker, Rule::LockWithoutTimeout)[0]
                .finding
                .help
                .as_deref(),
            Some("start the migration with SET lock_timeout = '5s' and retry on timeout")
        );
    }

    // ── opinion rules ──────────────────────────────────────────────────────

    const OPINIONS: &str = r#"
        CREATE TABLE opinions (
            id integer PRIMARY KEY,
            at timestamp,
            tags timestamp[],
            short varchar(10),
            unbound varchar,
            padded char(3),
            body text,
            serial_id serial
        );
    "#;

    fn opinion_findings(rules: &[Rule]) -> Vec<MigrationFinding> {
        lint(
            &[("001_opinions.sql", OPINIONS, MigrationLint::All)],
            true,
            &opinion_options(rules),
        )
    }

    #[test]
    fn opinion_rules_are_off_by_default() {
        let findings = lint(
            &[("001_opinions.sql", OPINIONS, MigrationLint::All)],
            true,
            &LintOptions::default(),
        );
        for rule in [
            Rule::PreferTimestamptz,
            Rule::PreferIdentity,
            Rule::PreferText,
            Rule::PreferBigintPk,
        ] {
            assert!(only(&findings, rule).is_empty(), "{rule}: {findings:?}");
        }
    }

    #[test]
    fn prefer_timestamptz_reports_timestamp_and_arrays() {
        let found = only(
            &opinion_findings(&[Rule::PreferTimestamptz]),
            Rule::PreferTimestamptz,
        );
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(
            found[0].finding.message,
            "public.opinions.at is timestamp without time zone: it stores no offset, so the \
             same instant reads differently per session TimeZone"
        );
        assert_eq!(found[0].finding.help.as_deref(), Some("use timestamptz"));
        assert_eq!(
            found[1].finding.message,
            "public.opinions.tags is timestamp without time zone: it stores no offset, so the \
             same instant reads differently per session TimeZone"
        );
    }

    #[test]
    fn prefer_identity_reports_serial_columns_only() {
        let found = only(
            &opinion_findings(&[Rule::PreferIdentity]),
            Rule::PreferIdentity,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].finding.message,
            "public.opinions.serial_id is a serial column"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some(
                "use GENERATED BY DEFAULT AS IDENTITY: the sequence then belongs to the column \
                 (permissions, dumps, ALTER TYPE follow it)"
            )
        );

        let findings = lint(
            &[(
                "001_identity.sql",
                "CREATE TABLE identities (id integer GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY);",
                MigrationLint::All,
            )],
            true,
            &opinion_options(&[Rule::PreferIdentity]),
        );
        assert!(
            only(&findings, Rule::PreferIdentity).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn prefer_text_reports_bounded_varchar_and_char() {
        let found = only(&opinion_findings(&[Rule::PreferText]), Rule::PreferText);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(
            found[0].finding.message,
            "public.opinions.short is varchar(10)"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some("use text, with a CHECK (char_length(short) <= 10) if the limit matters")
        );
        assert_eq!(
            found[1].finding.message,
            "public.opinions.padded is char(3): char pads with spaces"
        );
    }

    #[test]
    fn prefer_text_reports_arrays_and_skips_unlimited_varchar() {
        let findings = lint(
            &[(
                "001_text.sql",
                "CREATE TABLE texts (a varchar(10)[], b varchar, c text, d char(2)[]);",
                MigrationLint::All,
            )],
            true,
            &opinion_options(&[Rule::PreferText]),
        );
        let found = only(&findings, Rule::PreferText);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].finding.message, "public.texts.a is varchar(10)[]");
        assert_eq!(found[0].finding.help.as_deref(), Some("use text[]"));
        assert_eq!(
            found[1].finding.message,
            "public.texts.d is char(2)[]: char pads with spaces"
        );
        assert_eq!(found[1].finding.help.as_deref(), Some("use text[]"));
    }

    #[test]
    fn prefer_bigint_pk_reports_smallint_int_and_domain_primary_keys() {
        let findings = lint(
            &[(
                "001_pk.sql",
                "CREATE DOMAIN int_domain AS integer;
                 CREATE TABLE pk_small (id smallint PRIMARY KEY);
                 CREATE TABLE pk_int (id integer PRIMARY KEY);
                 CREATE TABLE pk_big (id bigint PRIMARY KEY);
                 CREATE TABLE pk_domain (id int_domain PRIMARY KEY);",
                MigrationLint::All,
            )],
            true,
            &opinion_options(&[Rule::PreferBigintPk]),
        );
        let found = only(&findings, Rule::PreferBigintPk);
        assert_eq!(found.len(), 3, "{findings:?}");
        assert_eq!(
            found[0].finding.message,
            "public.pk_small.id is an int2 primary key: it runs out at 32767"
        );
        assert_eq!(
            found[1].finding.message,
            "public.pk_int.id is an int4 primary key: it runs out at 2147483647"
        );
        assert_eq!(
            found[2].finding.message,
            "public.pk_domain.id is an int4 primary key: it runs out at 2147483647"
        );
        assert_eq!(found[0].finding.help.as_deref(), Some("use bigint"));
    }

    #[test]
    fn opinion_rules_follow_a_later_alter_column_type() {
        let base = "CREATE TABLE events (id bigint PRIMARY KEY, at timestamptz);";
        let findings = lint(
            &[
                ("001_base.sql", base, MigrationLint::All),
                (
                    "002_change.sql",
                    "ALTER TABLE events ALTER COLUMN at TYPE timestamp;",
                    MigrationLint::All,
                ),
            ],
            true,
            &opinion_options(&[Rule::PreferTimestamptz]),
        );
        let found = only(&findings, Rule::PreferTimestamptz);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(found[0].file, 1);
        let sql = "ALTER TABLE events ALTER COLUMN at TYPE timestamp;";
        assert_eq!(
            &sql[found[0].finding.span.clone()],
            "ALTER TABLE events ALTER COLUMN at TYPE timestamp"
        );

        let fixed = lint(
            &[
                (
                    "001_base.sql",
                    "CREATE TABLE events (id bigint PRIMARY KEY, at timestamp);",
                    MigrationLint::All,
                ),
                (
                    "002_change.sql",
                    "ALTER TABLE events ALTER COLUMN at TYPE timestamptz;",
                    MigrationLint::All,
                ),
            ],
            true,
            &opinion_options(&[Rule::PreferTimestamptz]),
        );
        assert!(
            only(&fixed, Rule::PreferTimestamptz).is_empty(),
            "{fixed:?}"
        );
    }

    #[test]
    fn opinion_rules_report_a_partitioned_table_once() {
        let findings = lint(
            &[(
                "001_partition.sql",
                "CREATE TABLE events (id integer PRIMARY KEY, at timestamp)
                     PARTITION BY RANGE (id);
                 CREATE TABLE events_1 PARTITION OF events FOR VALUES FROM (0) TO (10);",
                MigrationLint::All,
            )],
            true,
            &opinion_options(&[Rule::PreferTimestamptz, Rule::PreferBigintPk]),
        );
        assert_eq!(
            only(&findings, Rule::PreferTimestamptz).len(),
            1,
            "{findings:?}"
        );
        assert_eq!(
            only(&findings, Rule::PreferBigintPk).len(),
            1,
            "{findings:?}"
        );
    }

    #[test]
    fn opinion_rules_keep_the_original_creator_when_create_table_if_not_exists_is_a_no_op() {
        let base = "CREATE TABLE names (id integer PRIMARY KEY, at timestamp, short varchar(10));";
        let no_op = "-- typedpg-lint: allow(prefer_timestamptz, prefer_text, prefer_bigint_pk)\n\
                     CREATE TABLE IF NOT EXISTS names (
                         id integer PRIMARY KEY,
                         at timestamp,
                         short varchar(10)
                     );";
        let rules = [
            Rule::PreferTimestamptz,
            Rule::PreferText,
            Rule::PreferBigintPk,
        ];
        let findings = lint(
            &[
                ("001_base.sql", base, MigrationLint::All),
                ("002_noop.sql", no_op, MigrationLint::All),
            ],
            true,
            &opinion_options(&rules),
        );
        for rule in rules {
            let found = only(&findings, rule);
            assert_eq!(found.len(), 1, "{rule}: {findings:?}");
            assert_eq!(found[0].file, 0, "{rule}: {findings:?}");
        }
    }

    #[test]
    fn opinion_rules_keep_the_original_creator_when_create_table_as_if_not_exists_is_a_no_op() {
        let base = "CREATE TABLE copies (at timestamp, short varchar(10));";
        let no_op = "-- typedpg-lint: allow(prefer_timestamptz, prefer_text)\n\
                     CREATE TABLE IF NOT EXISTS copies AS
                         SELECT now()::timestamp AS at, 'x'::varchar(10) AS short;";
        let rules = [Rule::PreferTimestamptz, Rule::PreferText];
        let findings = lint(
            &[
                ("001_base.sql", base, MigrationLint::All),
                ("002_noop.sql", no_op, MigrationLint::All),
            ],
            true,
            &opinion_options(&rules),
        );
        for rule in rules {
            let found = only(&findings, rule);
            assert_eq!(found.len(), 1, "{rule}: {findings:?}");
            assert_eq!(found[0].file, 0, "{rule}: {findings:?}");
        }
    }

    #[test]
    fn allow_comments_suppress_the_new_rules_per_statement() {
        let base = ("001_base.sql", BASE, MigrationLint::None);

        let fk_sql = "ALTER TABLE posts ALTER COLUMN author_id TYPE bigint;
                      -- typedpg-lint: allow(fk_type_mismatch)
                      ALTER TABLE posts ADD CONSTRAINT posts_author_fk
                          FOREIGN KEY (author_id) REFERENCES users (id);";
        let findings = lint(
            &[base, ("002_fk.sql", fk_sql, MigrationLint::All)],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::FkTypeMismatch).is_empty(),
            "{findings:?}"
        );

        let findings = lint(
            &[
                base,
                (
                    "002_lock.sql",
                    "-- typedpg-lint: allow(lock_without_timeout)
                     ALTER TABLE users ADD COLUMN nickname text;",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::LockWithoutTimeout).is_empty(),
            "{findings:?}"
        );

        let findings = lint(
            &[
                base,
                (
                    "002_opinions.sql",
                    "-- typedpg-lint: allow(prefer_timestamptz, prefer_identity, prefer_text, prefer_bigint_pk)
                     CREATE TABLE names (
                         id integer PRIMARY KEY,
                         at timestamp,
                         short varchar(10),
                         serial_id serial
                     );",
                    MigrationLint::All,
                ),
            ],
            true,
            &opinion_options(&[
                Rule::PreferTimestamptz,
                Rule::PreferIdentity,
                Rule::PreferText,
                Rule::PreferBigintPk,
            ]),
        );
        for rule in [
            Rule::PreferTimestamptz,
            Rule::PreferIdentity,
            Rule::PreferText,
            Rule::PreferBigintPk,
        ] {
            assert!(only(&findings, rule).is_empty(), "{rule}: {findings:?}");
        }
    }

    #[test]
    fn schema_only_files_report_the_new_schema_rules() {
        let findings = lint(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_unchanged.sql",
                    "CREATE TABLE names (
                         id integer PRIMARY KEY,
                         at timestamp,
                         short varchar(10)
                     );",
                    MigrationLint::SchemaOnly,
                ),
            ],
            true,
            &opinion_options(&[
                Rule::PreferTimestamptz,
                Rule::PreferText,
                Rule::PreferBigintPk,
            ]),
        );
        assert!(only(&findings, Rule::LockWithoutTimeout).is_empty());
        for rule in [
            Rule::PreferTimestamptz,
            Rule::PreferText,
            Rule::PreferBigintPk,
        ] {
            let found: Vec<_> = only(&findings, rule)
                .into_iter()
                .filter(|finding| finding.file == 1)
                .collect();
            assert_eq!(found.len(), 1, "{rule}: {findings:?}");
            assert!(found[0].finding.help.is_some(), "{rule}: {findings:?}");
        }
    }

    // ── alter_table_rewrite: storage changes and filled columns ──────────────────

    #[test]
    fn alter_table_rewrite_reports_persistence_changes() {
        let found = only(
            &second("ALTER TABLE users SET UNLOGGED;"),
            Rule::AlterTableRewrite,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].finding.message,
            "ALTER TABLE rewrites every row of public.users under an ACCESS EXCLUSIVE lock"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some(
                "create a new table with the new setting, copy the rows in batches, then swap the tables"
            )
        );
        // Setting the persistence the table already has does nothing.
        assert!(
            only(
                &second("ALTER TABLE users SET LOGGED;"),
                Rule::AlterTableRewrite
            )
            .is_empty()
        );
        let findings = lint(
            &[
                (
                    "001_base.sql",
                    "CREATE UNLOGGED TABLE scratch (id integer PRIMARY KEY);",
                    MigrationLint::All,
                ),
                (
                    "002_logged.sql",
                    "ALTER TABLE scratch SET LOGGED;",
                    MigrationLint::All,
                ),
                (
                    "003_unlogged.sql",
                    "ALTER TABLE scratch SET UNLOGGED;",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::AlterTableRewrite);
        assert_eq!(found.len(), 2, "{findings:?}");
        assert_eq!((found[0].file, found[1].file), (1, 2), "{findings:?}");
        let findings = lint(
            &[
                (
                    "001_base.sql",
                    "CREATE UNLOGGED TABLE scratch (id integer PRIMARY KEY);",
                    MigrationLint::All,
                ),
                (
                    "002_unlogged.sql",
                    "ALTER TABLE scratch SET UNLOGGED;",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::AlterTableRewrite).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn alter_table_rewrite_reports_a_new_access_method_and_tablespace() {
        // Tables are taken to use heap, the default access method.
        for sql in [
            "ALTER TABLE users SET ACCESS METHOD heap;",
            "ALTER TABLE users SET ACCESS METHOD DEFAULT;",
        ] {
            assert!(
                only(&second(sql), Rule::AlterTableRewrite).is_empty(),
                "{sql}"
            );
        }
        let findings = second(
            "CREATE ACCESS METHOD heap2 TYPE TABLE HANDLER heap_tableam_handler;
             ALTER TABLE users SET ACCESS METHOD heap2;",
        );
        assert_eq!(
            only(&findings, Rule::AlterTableRewrite).len(),
            1,
            "{findings:?}"
        );

        // `pg_default`: a fresh PostgreSQL's only non-global tablespace —
        // a migration naming any other must create it first, and CREATE
        // TABLESPACE cannot run in the transaction these files apply in.
        let found = only(
            &second("ALTER TABLE users SET TABLESPACE pg_default;"),
            Rule::AlterTableRewrite,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].finding.message,
            "SET TABLESPACE copies every block of public.users under an ACCESS EXCLUSIVE lock"
        );
        // A partitioned table has no storage: these only set what its future
        // partitions get.
        let findings = lint(
            &[
                ("001_base.sql", PARTITIONED, MigrationLint::All),
                (
                    "002_move.sql",
                    "ALTER TABLE measurements SET TABLESPACE pg_default;",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::AlterTableRewrite).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn alter_table_rewrite_reports_identity_and_serial_columns() {
        for sql in [
            "ALTER TABLE users ADD COLUMN seq integer GENERATED ALWAYS AS IDENTITY;",
            "ALTER TABLE users ADD COLUMN seq bigint GENERATED BY DEFAULT AS IDENTITY;",
            "ALTER TABLE users ADD COLUMN seq serial;",
            "ALTER TABLE users ADD COLUMN seq bigserial;",
            "ALTER TABLE users ADD COLUMN seq integer DEFAULT nextval('users_seq');",
        ] {
            let sql = if sql.contains("users_seq") {
                format!("CREATE SEQUENCE users_seq; {sql}")
            } else {
                sql.to_owned()
            };
            let findings = second(&sql);
            assert_eq!(
                only(&findings, Rule::AlterTableRewrite).len(),
                1,
                "{sql}: {findings:?}"
            );
        }
        // A plain column, a constant default and a virtual generated column
        // are only catalog changes.
        for sql in [
            "ALTER TABLE users ADD COLUMN seq integer;",
            "ALTER TABLE users ADD COLUMN seq integer DEFAULT 7;",
            "ALTER TABLE users ADD COLUMN twice integer GENERATED ALWAYS AS (id * 2) VIRTUAL;",
        ] {
            assert!(
                only(&second(sql), Rule::AlterTableRewrite).is_empty(),
                "{sql}"
            );
        }
        // A table created in the same file has no rows to rewrite.
        let findings = second(
            "CREATE TABLE fresh (id integer PRIMARY KEY);
             ALTER TABLE fresh ADD COLUMN seq serial, SET UNLOGGED, SET TABLESPACE pg_default;",
        );
        assert!(
            only(&findings, Rule::AlterTableRewrite).is_empty(),
            "{findings:?}"
        );
    }

    // ── drop_index_blocking ────────────────────────────────────────────────

    #[test]
    fn drop_index_blocking_reports_a_non_concurrent_drop() {
        let found = only(
            &second("DROP INDEX users_email_idx;"),
            Rule::DropIndexBlocking,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].finding.message,
            "DROP INDEX without CONCURRENTLY takes an ACCESS EXCLUSIVE lock on public.users, \
             blocking every query on the table"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some(
                "use DROP INDEX CONCURRENTLY, in a migration whose first line is -- no-transaction"
            )
        );
        let found = only(
            &second(
                "CREATE INDEX posts_author_idx ON posts (author_id);
                 DROP INDEX users_email_idx, posts_author_idx;",
            ),
            Rule::DropIndexBlocking,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0]
                .finding
                .help
                .as_deref()
                .unwrap()
                .starts_with("use one DROP INDEX CONCURRENTLY per index"),
            "{found:?}"
        );
    }

    #[test]
    fn drop_index_blocking_ignores_concurrent_new_and_schema_only_drops() {
        let findings = second_with(
            "-- no-transaction\nDROP INDEX CONCURRENTLY users_email_idx;",
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::DropIndexBlocking).is_empty(),
            "{findings:?}"
        );
        let findings = second(
            "CREATE INDEX posts_author_idx ON posts (author_id);
             DROP INDEX posts_author_idx;",
        );
        assert!(
            only(&findings, Rule::DropIndexBlocking).is_empty(),
            "{findings:?}"
        );
        let findings = lint(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_drop.sql",
                    "DROP INDEX users_email_idx;",
                    MigrationLint::SchemaOnly,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::DropIndexBlocking).is_empty(),
            "{findings:?}"
        );
    }

    // ── rebuild_blocking ───────────────────────────────────────────────────

    #[test]
    fn rebuild_blocking_reports_rebuilds_of_existing_tables() {
        for (sql, message) in [
            (
                "REINDEX TABLE users;",
                "REINDEX without CONCURRENTLY blocks writes on public.users, and reads that use \
                 the indexes it rebuilds, for the whole rebuild",
            ),
            (
                "REINDEX INDEX users_email_idx;",
                "REINDEX without CONCURRENTLY blocks writes on public.users, and reads that use \
                 the indexes it rebuilds, for the whole rebuild",
            ),
            (
                "REINDEX SCHEMA public;",
                "REINDEX without CONCURRENTLY blocks writes on every table of schema public, and \
                 reads that use the indexes it rebuilds, for the whole rebuild",
            ),
            (
                "VACUUM FULL users;",
                "VACUUM FULL rewrites public.users under an ACCESS EXCLUSIVE lock, blocking every \
                 query on it for the whole rebuild",
            ),
            (
                "VACUUM (FULL) users;",
                "VACUUM FULL rewrites public.users under an ACCESS EXCLUSIVE lock, blocking every \
                 query on it for the whole rebuild",
            ),
            (
                "VACUUM FULL;",
                "VACUUM FULL rewrites every table under an ACCESS EXCLUSIVE lock, blocking every \
                 query on it for the whole rebuild",
            ),
            (
                "CLUSTER users USING users_email_idx;",
                "CLUSTER rewrites public.users under an ACCESS EXCLUSIVE lock, blocking every \
                 query on it for the whole rebuild",
            ),
            (
                "REPACK users;",
                "REPACK rewrites public.users under an ACCESS EXCLUSIVE lock, blocking every \
                 query on it for the whole rebuild",
            ),
        ] {
            let findings = second_with(sql, false, &LintOptions::default());
            let found = only(&findings, Rule::RebuildBlocking);
            assert_eq!(found.len(), 1, "{sql}: {findings:?}");
            assert_eq!(found[0].finding.message, message, "{sql}");
        }
    }

    #[test]
    fn rebuild_blocking_ignores_concurrent_and_new_rebuilds() {
        for sql in [
            "REINDEX (CONCURRENTLY) TABLE users;",
            "REINDEX TABLE CONCURRENTLY users;",
            "REPACK (CONCURRENTLY) users;",
            "VACUUM users;",
            "VACUUM (FULL false) users;",
            "CREATE TABLE fresh (id integer PRIMARY KEY); REINDEX TABLE fresh;",
            "CREATE TABLE fresh (id integer PRIMARY KEY); VACUUM FULL fresh;",
        ] {
            let findings = second_with(sql, false, &LintOptions::default());
            assert!(
                only(&findings, Rule::RebuildBlocking).is_empty(),
                "{sql}: {findings:?}"
            );
        }
        let findings = lint(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_rebuild.sql",
                    "REINDEX TABLE users;",
                    MigrationLint::SchemaOnly,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::RebuildBlocking).is_empty(),
            "{findings:?}"
        );
    }

    // ── detach_partition_blocking ──────────────────────────────────────────

    #[test]
    fn detach_partition_blocking_reports_a_non_concurrent_detach() {
        let findings = lint(
            &[
                ("001_base.sql", PARTITIONED, MigrationLint::All),
                (
                    "002_detach.sql",
                    "ALTER TABLE measurements DETACH PARTITION measurements_1;",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::DetachPartitionBlocking);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            found[0].finding.message,
            "DETACH PARTITION without CONCURRENTLY takes an ACCESS EXCLUSIVE lock on \
             public.measurements, blocking every query on the partitioned table"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some(
                "use DETACH PARTITION … CONCURRENTLY, in a migration whose first line is -- no-transaction"
            )
        );
        // With a default partition, CONCURRENTLY is refused.
        let findings = lint(
            &[
                (
                    "001_base.sql",
                    &format!(
                        "{PARTITIONED} CREATE TABLE measurements_other PARTITION OF measurements DEFAULT;"
                    ),
                    MigrationLint::All,
                ),
                (
                    "002_detach.sql",
                    "ALTER TABLE measurements DETACH PARTITION measurements_1;",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::DetachPartitionBlocking);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert!(
            found[0].finding.help.as_deref().unwrap().starts_with(
                "CONCURRENTLY is not allowed while public.measurements has a default partition"
            ),
            "{found:?}"
        );
    }

    #[test]
    fn detach_partition_blocking_ignores_concurrent_and_new_detaches() {
        let findings = lint(
            &[
                ("001_base.sql", PARTITIONED, MigrationLint::All),
                (
                    "002_detach.sql",
                    "ALTER TABLE measurements DETACH PARTITION measurements_1 CONCURRENTLY;",
                    MigrationLint::All,
                ),
            ],
            false,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::DetachPartitionBlocking).is_empty(),
            "{findings:?}"
        );
        let findings = lint(
            &[(
                "001_all.sql",
                &format!("{PARTITIONED} ALTER TABLE measurements DETACH PARTITION measurements_1;"),
                MigrationLint::All,
            )],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::DetachPartitionBlocking).is_empty(),
            "{findings:?}"
        );
    }

    // ── validate_constraint_blocking ───────────────────────────────────────

    #[test]
    fn validate_constraint_blocking_reports_a_validate_under_the_add_lock() {
        let text = "ALTER TABLE users ADD CONSTRAINT users_id_positive CHECK (id > 0) NOT VALID;
                    ALTER TABLE users VALIDATE CONSTRAINT users_id_positive;";
        let found = only(&second(text), Rule::ValidateConstraintBlocking);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            &text[found[0].finding.span.clone()],
            "ALTER TABLE users VALIDATE CONSTRAINT users_id_positive"
        );
        assert_eq!(
            found[0].finding.message,
            "VALIDATE CONSTRAINT users_id_positive runs in the transaction that added it NOT \
             VALID: ADD CONSTRAINT's lock on public.users is still held, so the scan blocks \
             writes on the table"
        );
        // A foreign key, both in one statement (ADD CONSTRAINT runs in an
        // earlier ALTER TABLE pass than VALIDATE), and an explicit
        // transaction in a file the runner does not wrap.
        for (sql, use_transaction) in [
            (
                "ALTER TABLE users ADD CONSTRAINT users_id_positive CHECK (id > 0) NOT VALID, \
                 VALIDATE CONSTRAINT users_id_positive;",
                false,
            ),
            (
                "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) \
                 REFERENCES users (id) NOT VALID;
                 ALTER TABLE posts VALIDATE CONSTRAINT posts_author_fk;",
                true,
            ),
            (
                "BEGIN;
                 ALTER TABLE users ADD CONSTRAINT users_id_positive CHECK (id > 0) NOT VALID;
                 ALTER TABLE users VALIDATE CONSTRAINT users_id_positive;
                 COMMIT;",
                false,
            ),
        ] {
            let findings = second_with(sql, use_transaction, &LintOptions::default());
            assert_eq!(
                only(&findings, Rule::ValidateConstraintBlocking).len(),
                1,
                "{sql}: {findings:?}"
            );
        }
        // The transaction is tracked whether or not lock_without_timeout
        // runs.
        let mut config = LintConfig::default();
        config
            .levels
            .insert("lock_without_timeout".to_owned(), LintLevel::Off);
        let findings = second_with(text, true, &LintOptions::from_config(&config));
        assert_eq!(
            only(&findings, Rule::ValidateConstraintBlocking).len(),
            1,
            "{findings:?}"
        );
    }

    #[test]
    fn validate_constraint_blocking_ignores_a_validate_after_the_commit() {
        let add = "ALTER TABLE users ADD CONSTRAINT users_id_positive CHECK (id > 0) NOT VALID;";
        let validate = "ALTER TABLE users VALIDATE CONSTRAINT users_id_positive;";
        // A later migration.
        let findings = lint(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                ("002_add.sql", add, MigrationLint::All),
                ("003_validate.sql", validate, MigrationLint::All),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::ValidateConstraintBlocking).is_empty(),
            "{findings:?}"
        );
        for (sql, use_transaction) in [
            // Each statement commits on its own.
            (format!("{add}\n{validate}"), false),
            (format!("-- no-transaction\n{add}\n{validate}"), true),
            (format!("BEGIN; {add} COMMIT;\n{validate}"), false),
            // A constraint the file validates while adding it was not added
            // NOT VALID.
            (
                "ALTER TABLE users ADD CONSTRAINT users_id_positive CHECK (id > 0);
                 ALTER TABLE users VALIDATE CONSTRAINT users_id_positive;"
                    .to_owned(),
                true,
            ),
            // A table created in the same file.
            (
                "CREATE TABLE fresh (id integer PRIMARY KEY);
                 ALTER TABLE fresh ADD CONSTRAINT fresh_id_positive CHECK (id > 0) NOT VALID;
                 ALTER TABLE fresh VALIDATE CONSTRAINT fresh_id_positive;"
                    .to_owned(),
                true,
            ),
        ] {
            let findings = second_with(&sql, use_transaction, &LintOptions::default());
            assert!(
                only(&findings, Rule::ValidateConstraintBlocking).is_empty(),
                "{sql}: {findings:?}"
            );
        }
    }

    // ── attach_partition_scan ──────────────────────────────────────────────

    #[test]
    fn attach_partition_scan_reports_a_partition_without_a_check() {
        let attach = "ALTER TABLE measurements ATTACH PARTITION measurements_new \
                      FOR VALUES FROM (100) TO (200);";
        let attach_with = |before: &str| {
            lint(
                &[
                    ("001_base.sql", PARTITIONED, MigrationLint::All),
                    ("002_check.sql", before, MigrationLint::All),
                    ("003_attach.sql", attach, MigrationLint::All),
                ],
                true,
                &LintOptions::default(),
            )
        };
        let findings = attach_with("SELECT 1;");
        let found = only(&findings, Rule::AttachPartitionScan);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(found[0].file, 2);
        assert_eq!(
            found[0].finding.message,
            "ATTACH PARTITION scans every row of public.measurements_new under an ACCESS \
             EXCLUSIVE lock to check it fits the partition bound"
        );
        // A CHECK that proves nothing: not validated, not enforced, or not
        // on the key.
        for check in [
            "ALTER TABLE measurements_new ADD CONSTRAINT bound CHECK (id >= 100 AND id < 200) NOT VALID;",
            "ALTER TABLE measurements_new ADD CONSTRAINT bound CHECK (id >= 100 AND id < 200) NOT ENFORCED;",
            "ALTER TABLE measurements_new ADD CONSTRAINT recent CHECK (at > '2020-01-01');",
        ] {
            let findings = attach_with(check);
            assert_eq!(
                only(&findings, Rule::AttachPartitionScan).len(),
                1,
                "{check}: {findings:?}"
            );
        }
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some(
                "first add a CHECK constraint on public.measurements_new that implies the bound, \
                 with NOT NULL on the key columns (NOT VALID, then VALIDATE CONSTRAINT in an \
                 earlier migration): PostgreSQL then skips the scan"
            )
        );
        // A CHECK that matches the bound but leaves the key nullable: the
        // partition constraint's `id IS NOT NULL` is not implied (a CHECK
        // passes on NULL), so PostgreSQL still scans.
        let findings = attach_with(
            "ALTER TABLE measurements_new ADD CONSTRAINT bound CHECK (id >= 100 AND id < 200);",
        );
        assert_eq!(
            only(&findings, Rule::AttachPartitionScan).len(),
            1,
            "{findings:?}"
        );
        // With the key NOT NULL (or IS NOT NULL in the check), it is
        // implied.
        for before in [
            "ALTER TABLE measurements_new ALTER COLUMN id SET NOT NULL;
             ALTER TABLE measurements_new ADD CONSTRAINT bound CHECK (id >= 100 AND id < 200);",
            "ALTER TABLE measurements_new ADD CONSTRAINT bound
                 CHECK (id IS NOT NULL AND id >= 100 AND id < 200);",
        ] {
            let findings = attach_with(before);
            assert!(
                only(&findings, Rule::AttachPartitionScan).is_empty(),
                "{before}: {findings:?}"
            );
        }
    }

    /// The `attach_partition_scan` findings of attaching `measurements_new`
    /// with `bound` to a table partitioned by `key`, after `before`.
    fn attach_scans(key: &str, columns: &str, before: &str, bound: &str) -> Vec<String> {
        let base = format!(
            "CREATE TABLE measurements ({columns}) PARTITION BY {key};
             CREATE TABLE measurements_new ({columns});"
        );
        let attach = format!("ALTER TABLE measurements ATTACH PARTITION measurements_new {bound};");
        let findings = lint(
            &[
                ("001_base.sql", &base, MigrationLint::All),
                ("002_before.sql", before, MigrationLint::All),
                ("003_attach.sql", &attach, MigrationLint::All),
            ],
            true,
            &LintOptions::default(),
        );
        only(&findings, Rule::AttachPartitionScan)
            .iter()
            .map(|found| found.finding.message.clone())
            .collect()
    }

    #[test]
    fn attach_partition_scan_proves_range_bounds_from_checks() {
        let columns = "id integer NOT NULL, at timestamp";
        let range = "FOR VALUES FROM (1000) TO (2000)";
        for (check, scans) in [
            // A CHECK on the key that doesn't imply the bound.
            ("CHECK (id > 0)", true),
            ("CHECK (id >= 1000)", true),
            ("CHECK (id >= 1000 AND id <= 2000)", true),
            ("CHECK (id >= 999 AND id < 2000)", true),
            ("CHECK (id >= 1000 OR id < 2000)", true),
            ("CHECK (id <> 5)", true),
            ("CHECK (id::bigint >= 1000 AND id::bigint < 2000)", true),
            ("CHECK (id >= 1000.5 AND id < 2000)", true),
            // Ones that do.
            ("CHECK (id >= 1000 AND id < 2000)", false),
            ("CHECK (id > 1000 AND id < 1500)", false),
            ("CHECK (id BETWEEN 1000 AND 1999)", false),
            ("CHECK (1000 <= id AND 2000 > id)", false),
            ("CHECK (id IN (1000, 1500, 1999))", false),
            ("CHECK (id = ANY (ARRAY[1000, 1001]))", false),
            ("CHECK (id >= '1000' AND id < '2000')", false),
        ] {
            let before = format!("ALTER TABLE measurements_new ADD CONSTRAINT bound {check};");
            assert_eq!(
                !attach_scans("RANGE (id)", columns, &before, range).is_empty(),
                scans,
                "{check}"
            );
        }
        // Two CHECKs together.
        assert!(
            attach_scans(
                "RANGE (id)",
                columns,
                "ALTER TABLE measurements_new ADD CONSTRAINT low CHECK (id >= 1000);
                 ALTER TABLE measurements_new ADD CONSTRAINT high CHECK (id < 2000);",
                range,
            )
            .is_empty()
        );
        // MINVALUE / MAXVALUE leave that side unchecked.
        assert!(
            attach_scans(
                "RANGE (id)",
                columns,
                "ALTER TABLE measurements_new ADD CONSTRAINT bound CHECK (id < 2000);",
                "FOR VALUES FROM (MINVALUE) TO (2000)",
            )
            .is_empty()
        );
        // A timestamp key, its bound and check written alike.
        assert!(
            attach_scans(
                "RANGE (at)",
                "id integer, at timestamp NOT NULL",
                "ALTER TABLE measurements_new ADD CONSTRAINT bound
                     CHECK (at >= '2024-01-01' AND at < '2024-02-01');",
                "FOR VALUES FROM ('2024-01-01') TO ('2024-02-01')",
            )
            .is_empty()
        );
        assert_eq!(
            attach_scans(
                "RANGE (at)",
                "id integer, at timestamp NOT NULL",
                "ALTER TABLE measurements_new ADD CONSTRAINT bound
                     CHECK (at >= '2024-01-01' AND at < '2024-03-01');",
                "FOR VALUES FROM ('2024-01-01') TO ('2024-02-01')",
            )
            .len(),
            1
        );
    }

    /// Each case's `pg` is what PostgreSQL 19.0 did (its DEBUG1 "partition
    /// constraint for table … is implied by existing constraints" message,
    /// or its absence), measured with the same tables; `lint` is what the
    /// rule reports, which differs only where it can't tell and reports.
    /// `CHECK (b = true)` for `IN (true, false)` and `CHECK (b = false)` for
    /// `FROM (false) TO (true)` were once silent although PostgreSQL scans
    /// (it folds the CHECK to `b` / `NOT b`).
    #[test]
    fn attach_partition_scan_agrees_with_postgresql() {
        let one_to_three = "FOR VALUES FROM (1) TO (3)";
        let january = "FOR VALUES FROM ('2024-01-01') TO ('2024-02-01')";
        for (columns, key, check, bound, pg, lint) in [
            (
                "n numeric NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1.0 AND n < 3.0)",
                one_to_three,
                false,
                false,
            ),
            (
                "n numeric NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1.5 AND n < 2.5)",
                one_to_three,
                false,
                false,
            ),
            (
                "n numeric NOT NULL",
                "RANGE (n)",
                "CHECK (n >= '1.5' AND n < '2.5')",
                one_to_three,
                false,
                false,
            ),
            (
                "n numeric NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1 AND n <= 3)",
                one_to_three,
                true,
                true,
            ),
            (
                "n numeric(5,2) NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1.001 AND n < 2.999)",
                one_to_three,
                false,
                false,
            ),
            (
                "n float8 NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1 AND n < 3)",
                one_to_three,
                false,
                false,
            ),
            (
                "n bigint NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1 AND n < 2)",
                one_to_three,
                false,
                false,
            ),
            (
                "n smallint NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1 AND n < 2)",
                one_to_three,
                false,
                false,
            ),
            (
                "n bigint NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 3000000000 AND n < 3100000000)",
                "FOR VALUES FROM (3000000000) TO (3500000000)",
                false,
                false,
            ),
            (
                "n integer NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1::bigint AND n < 3)",
                one_to_three,
                false,
                false,
            ),
            (
                "n integer NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1.5 AND n < 3)",
                one_to_three,
                true,
                true,
            ),
            (
                "d date NOT NULL",
                "RANGE (d)",
                "CHECK (d >= '2024-01-02' AND d < '2024-01-20')",
                january,
                false,
                false,
            ),
            (
                "d date NOT NULL",
                "RANGE (d)",
                "CHECK (d >= DATE '2024-01-01' AND d < DATE '2024-02-01')",
                january,
                false,
                false,
            ),
            (
                "at timestamptz NOT NULL",
                "RANGE (at)",
                "CHECK (at >= '2024-01-02' AND at < '2024-01-20')",
                january,
                false,
                false,
            ),
            (
                "s text COLLATE \"C\" NOT NULL",
                "RANGE (s)",
                "CHECK (s >= 'b' AND s < 'c')",
                "FOR VALUES FROM ('a') TO ('m')",
                false,
                false,
            ),
            (
                "s text NOT NULL",
                "RANGE (s)",
                "CHECK (s >= 'a' AND s < 'm')",
                "FOR VALUES FROM ('a') TO ('m')",
                false,
                false,
            ),
            // The key's collation is not the column's: the CHECK compares
            // under another one.
            (
                "s text NOT NULL",
                "RANGE (s COLLATE \"C\")",
                "CHECK (s >= 'a' AND s < 'm')",
                "FOR VALUES FROM ('a') TO ('m')",
                true,
                true,
            ),
            (
                "code varchar(5) NOT NULL",
                "LIST (code)",
                "CHECK (code IN ('a', 'b'))",
                "FOR VALUES IN ('a', 'b', 'c')",
                false,
                false,
            ),
            (
                "u uuid NOT NULL",
                "LIST (u)",
                "CHECK (u = '00000000-0000-0000-0000-000000000001')",
                "FOR VALUES IN ('00000000-0000-0000-0000-000000000001')",
                false,
                false,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (b = true)",
                "FOR VALUES IN (true)",
                false,
                false,
            ),
            // Strings order under the key's collation: known for C / POSIX
            // and the other collations ordering by code point; under the
            // database's default collation or an ICU / libc locale the rule
            // can't tell, and reports.
            (
                "s text NOT NULL",
                "RANGE (s)",
                "CHECK (s >= 'b' AND s < 'c')",
                "FOR VALUES FROM ('a') TO ('m')",
                false,
                true,
            ),
            (
                "s text COLLATE \"POSIX\" NOT NULL",
                "RANGE (s)",
                "CHECK (s >= 'b' AND s < 'c')",
                "FOR VALUES FROM ('a') TO ('m')",
                false,
                false,
            ),
            (
                "s text COLLATE \"POSIX\" NOT NULL",
                "RANGE (s)",
                "CHECK (s >= 'B' AND s < 'c')",
                "FOR VALUES FROM ('a') TO ('m')",
                true,
                true,
            ),
            (
                "s text COLLATE \"ucs_basic\" NOT NULL",
                "RANGE (s)",
                "CHECK (s >= 'b' AND s < 'c')",
                "FOR VALUES FROM ('a') TO ('m')",
                false,
                false,
            ),
            (
                "s text COLLATE \"en-x-icu\" NOT NULL",
                "RANGE (s)",
                "CHECK (s >= 'b' AND s < 'c')",
                "FOR VALUES FROM ('a') TO ('m')",
                false,
                true,
            ),
            // date against timestamp compare across types in datetime_ops
            // (a date is its midnight); the operators with timestamptz are
            // only stable, and predtest doesn't use them.
            (
                "d date NOT NULL",
                "RANGE (d)",
                "CHECK (d >= '2024-01-01'::timestamp AND d < '2024-02-01'::timestamp)",
                january,
                false,
                false,
            ),
            (
                "d date NOT NULL",
                "RANGE (d)",
                "CHECK (d >= '2024-01-01 00:00:01'::timestamp AND d < '2024-01-31 12:00'::timestamp)",
                january,
                false,
                false,
            ),
            (
                "d date NOT NULL",
                "RANGE (d)",
                "CHECK (d >= '2023-12-31 23:59:59'::timestamp AND d < '2024-02-01'::timestamp)",
                january,
                true,
                true,
            ),
            (
                "d date NOT NULL",
                "RANGE (d)",
                "CHECK (d >= '2024-01-01'::timestamp AND d <= '2024-02-01'::timestamp)",
                january,
                true,
                true,
            ),
            (
                "d date NOT NULL",
                "RANGE (d)",
                "CHECK (d >= TIMESTAMP '-infinity' AND d < TIMESTAMP '2024-02-01')",
                "FOR VALUES FROM ('-infinity') TO ('2024-02-01')",
                false,
                false,
            ),
            (
                "d date NOT NULL",
                "RANGE (d)",
                "CHECK (d >= '2024-01-01'::timestamptz AND d < '2024-02-01'::timestamptz)",
                january,
                true,
                true,
            ),
            (
                "d date NOT NULL",
                "LIST (d)",
                "CHECK (d IN ('2024-01-01'::timestamp, '2024-01-02'::timestamp))",
                "FOR VALUES IN ('2024-01-01', '2024-01-02', '2024-01-03')",
                false,
                false,
            ),
            (
                "at timestamp NOT NULL",
                "RANGE (at)",
                "CHECK (at >= DATE '2024-01-02' AND at < DATE '2024-01-20')",
                january,
                false,
                false,
            ),
            (
                "at timestamp(0) NOT NULL",
                "RANGE (at)",
                "CHECK (at >= '2024-01-01'::date AND at < '2024-02-01'::date)",
                january,
                false,
                false,
            ),
            (
                "at timestamp NOT NULL",
                "RANGE (at)",
                "CHECK (at >= DATE '2023-12-31' AND at < DATE '2024-01-20')",
                january,
                true,
                true,
            ),
            (
                "at timestamp NOT NULL",
                "RANGE (at)",
                "CHECK (at >= '2024-01-01'::timestamptz AND at < '2024-02-01'::timestamptz)",
                january,
                true,
                true,
            ),
            (
                "at timestamptz NOT NULL",
                "RANGE (at)",
                "CHECK (at >= '2024-01-01'::date AND at < '2024-02-01'::date)",
                january,
                true,
                true,
            ),
            (
                "at timestamptz NOT NULL",
                "RANGE (at)",
                "CHECK (at >= '2024-01-01'::timestamp AND at < '2024-02-01'::timestamp)",
                january,
                true,
                true,
            ),
            // An integer constant for a numeric key is folded to a numeric
            // one; an integer key against a numeric constant is cast, and
            // proves nothing. A float key's int / float4 / numeric constant
            // is not modeled.
            (
                "n numeric NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1::integer AND n < 3::bigint)",
                one_to_three,
                false,
                false,
            ),
            (
                "n numeric NOT NULL",
                "RANGE (n)",
                "CHECK (n >= '1'::smallint AND n < 2::int)",
                one_to_three,
                false,
                false,
            ),
            (
                "n numeric NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 3000000000::bigint AND n < '3100000000'::int8)",
                "FOR VALUES FROM (3000000000) TO (3500000000)",
                false,
                false,
            ),
            (
                "n numeric NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1::integer AND n <= 3::integer)",
                one_to_three,
                true,
                true,
            ),
            (
                "n integer NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1::numeric AND n < 3::numeric)",
                one_to_three,
                true,
                true,
            ),
            (
                "n float8 NOT NULL",
                "RANGE (n)",
                "CHECK (n >= 1::integer AND n < 3::integer)",
                one_to_three,
                false,
                false,
            ),
            // A boolean key's `b = true` / `b <> true` is folded to `b` /
            // `NOT b`, on both sides — a one-value list too — but neither an
            // `= ANY (ARRAY[…])` element nor a range's `>=` / `<` is: `b`
            // implies only `b`, and an unfolded `b = true` implies `b`.
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (b)",
                "FOR VALUES IN (true)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (NOT b)",
                "FOR VALUES IN (false)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (b = false)",
                "FOR VALUES IN (false)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (b <> true)",
                "FOR VALUES IN (false)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (true = b)",
                "FOR VALUES IN (true)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (NOT NOT b)",
                "FOR VALUES IN (true)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (NOT (b = false))",
                "FOR VALUES IN (true)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (b IN (true))",
                "FOR VALUES IN (true)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (b = ANY (ARRAY[true]))",
                "FOR VALUES IN (true)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (b IN (true, false))",
                "FOR VALUES IN (true, false)",
                false,
                false,
            ),
            (
                "b boolean",
                "LIST (b)",
                "CHECK (b)",
                "FOR VALUES IN (true, NULL)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (NOT b)",
                "FOR VALUES IN (true)",
                true,
                true,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (b)",
                "FOR VALUES IN (true, false)",
                true,
                true,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (b = true)",
                "FOR VALUES IN (true, false)",
                true,
                true,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (b = ANY (ARRAY[true, false]))",
                "FOR VALUES IN (true)",
                true,
                true,
            ),
            (
                "b boolean NOT NULL",
                "LIST (b)",
                "CHECK (b IS TRUE)",
                "FOR VALUES IN (true)",
                true,
                true,
            ),
            (
                "b boolean NOT NULL",
                "RANGE (b)",
                "CHECK (b = false)",
                "FOR VALUES FROM (false) TO (true)",
                true,
                true,
            ),
            (
                "b boolean NOT NULL",
                "RANGE (b)",
                "CHECK (b >= false AND b < true)",
                "FOR VALUES FROM (false) TO (true)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL, n integer NOT NULL",
                "RANGE (b, n)",
                "CHECK (b AND n >= 1 AND n < 5)",
                "FOR VALUES FROM (true, 1) TO (true, 5)",
                false,
                false,
            ),
            (
                "b boolean NOT NULL, n integer NOT NULL",
                "RANGE (b, n)",
                "CHECK (b = true AND n >= 1 AND n < 5)",
                "FOR VALUES FROM (true, 1) TO (true, 5)",
                false,
                false,
            ),
            // A bound cast to another type is coerced to the key's before
            // the proof: '2024-01-01 12:00'::timestamp is the date
            // 2024-01-01, DATE '2024-01-01' the timestamp at its
            // midnight, 'a'::char(3) the text 'a'.
            (
                "d date NOT NULL",
                "RANGE (d)",
                "CHECK (d >= DATE '2024-01-01' AND d < DATE '2024-02-01')",
                "FOR VALUES FROM ('2024-01-01 12:00'::timestamp) TO ('2024-02-01')",
                false,
                false,
            ),
            (
                "d date NOT NULL",
                "RANGE (d)",
                "CHECK (d >= DATE '2023-12-31' AND d < DATE '2024-02-01')",
                "FOR VALUES FROM ('2024-01-01 12:00'::timestamp) TO ('2024-02-01')",
                true,
                true,
            ),
            (
                "t timestamp NOT NULL",
                "RANGE (t)",
                "CHECK (t >= '2024-01-01' AND t < '2024-02-01')",
                "FOR VALUES FROM (DATE '2024-01-01') TO (DATE '2024-02-01')",
                false,
                false,
            ),
            (
                "t timestamp NOT NULL",
                "RANGE (t)",
                "CHECK (t >= '2023-12-31 23:59:59' AND t < '2024-02-01')",
                "FOR VALUES FROM (DATE '2024-01-01') TO (DATE '2024-02-01')",
                true,
                true,
            ),
            (
                "s text COLLATE \"C\" NOT NULL",
                "RANGE (s)",
                "CHECK (s >= 'A' AND s < 'm')",
                "FOR VALUES FROM ('a'::char(3)) TO ('m')",
                true,
                true,
            ),
            // Not 'a  ': the blanks char(3) pads with go with the cast to text.
            (
                "s text COLLATE \"C\" NOT NULL",
                "RANGE (s)",
                "CHECK (s >= 'a ' AND s < 'm')",
                "FOR VALUES FROM ('a'::char(3)) TO ('m')",
                false,
                false,
            ),
            (
                "s text COLLATE \"C\" NOT NULL",
                "RANGE (s)",
                "CHECK (s >= 'a' AND s < 'm')",
                "FOR VALUES FROM ('a'::char(3)) TO ('m')",
                false,
                false,
            ),
            (
                "s text COLLATE \"C\" NOT NULL",
                "LIST (s)",
                "CHECK (s = 'ab')",
                "FOR VALUES IN ('abc'::varchar(2))",
                false,
                false,
            ),
            (
                "s text COLLATE \"C\" NOT NULL",
                "LIST (s)",
                "CHECK (s = 'abc')",
                "FOR VALUES IN ('abc'::varchar(2))",
                true,
                true,
            ),
        ] {
            let before = format!("ALTER TABLE measurements_new ADD CONSTRAINT bound {check};");
            let reported = !attach_scans(key, columns, &before, bound).is_empty();
            assert_eq!(
                reported, lint,
                "{columns} / {key} / {check} / {bound} (pg: {pg})"
            );
            // A report where PostgreSQL scans is never missing.
            assert!(!pg || reported, "{check}");
        }
        // A domain over boolean or date compares as its base type (both
        // sides read the column through the same relabeling).
        for (columns, key, check, bound, pg) in [
            (
                "b dbool NOT NULL",
                "LIST (b)",
                "CHECK (b = true)",
                "FOR VALUES IN (true)",
                false,
            ),
            (
                "b dbool NOT NULL",
                "LIST (b)",
                "CHECK (b = true)",
                "FOR VALUES IN (true, false)",
                true,
            ),
            (
                "d ddate NOT NULL",
                "RANGE (d)",
                "CHECK (d >= '2024-01-01'::timestamp AND d < '2024-02-01'::timestamp)",
                january,
                false,
            ),
        ] {
            let findings = lint(
                &[
                    (
                        "001_base.sql",
                        &format!(
                            "CREATE DOMAIN dbool AS boolean;
                             CREATE DOMAIN ddate AS date;
                             CREATE TABLE measurements ({columns}) PARTITION BY {key};
                             CREATE TABLE measurements_new ({columns});
                             ALTER TABLE measurements_new ADD CONSTRAINT bound {check};"
                        ),
                        MigrationLint::All,
                    ),
                    (
                        "002_attach.sql",
                        &format!(
                            "ALTER TABLE measurements ATTACH PARTITION measurements_new {bound};"
                        ),
                        MigrationLint::All,
                    ),
                ],
                true,
                &LintOptions::default(),
            );
            assert_eq!(
                !only(&findings, Rule::AttachPartitionScan).is_empty(),
                pg,
                "{columns} / {check} / {bound}: {findings:?}"
            );
        }
        // A NOT NULL constraint that is NOT VALID proves nothing.
        assert_eq!(
            attach_scans(
                "RANGE (id)",
                "id integer",
                "ALTER TABLE measurements_new ADD CONSTRAINT nn NOT NULL id NOT VALID;
                 ALTER TABLE measurements_new ADD CONSTRAINT bound CHECK (id >= 1000 AND id < 2000);",
                "FOR VALUES FROM (1000) TO (2000)",
            )
            .len(),
            1
        );
    }

    /// A `timestamptz` bound on a `timestamp` key is converted in the
    /// session's TimeZone: under a zone whose offset changed over time the
    /// analyzer can't tell, so it never proves the attach skips its scan —
    /// nor rejects the bound. Read as UTC, 23:30 the day before would be
    /// proven within the CHECK; in Berlin it is 00:30, past the CHECK's
    /// lower end, and PostgreSQL 19.0 scans.
    #[test]
    fn attach_partition_scan_reports_a_bound_read_in_an_unknown_zone() {
        let findings = lint(
            &[
                (
                    "001_base.sql",
                    "CREATE TABLE m (t timestamp NOT NULL) PARTITION BY RANGE (t);
                     CREATE TABLE m1 (t timestamp NOT NULL,
                         CHECK (t >= '2024-01-01' AND t < '2024-02-01'));",
                    MigrationLint::All,
                ),
                (
                    "002_attach.sql",
                    "SET TIME ZONE 'Europe/Berlin';
                     ALTER TABLE m ATTACH PARTITION m1
                         FOR VALUES FROM ('2023-12-31 23:30+00'::timestamptz) TO ('2024-02-01');",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert_eq!(
            only(&findings, Rule::AttachPartitionScan).len(),
            1,
            "{findings:?}"
        );
    }

    /// A CHECK on a timestamptz key written without a zone, in a migration
    /// whose zone is unknown, is stored as written; the same text in a
    /// bound read at UTC−5 is five hours later, and PostgreSQL 19.0 scans.
    #[test]
    fn attach_partition_scan_never_proves_by_the_text_of_a_check_read_in_another_zone() {
        let findings = lint(
            &[
                (
                    "001_base.sql",
                    "CREATE TABLE m (t timestamptz NOT NULL) PARTITION BY RANGE (t);
                     CREATE TABLE m1 (t timestamptz NOT NULL,
                         CHECK (t >= '2024-01-01 00:00' AND t < '2024-02-01 00:00'));",
                    MigrationLint::All,
                ),
                (
                    "002_attach.sql",
                    "SET TIME ZONE INTERVAL '-05:00' HOUR TO MINUTE;
                     ALTER TABLE m ATTACH PARTITION m1
                         FOR VALUES FROM ('2024-01-01 00:00') TO ('2024-02-01 00:00');",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert_eq!(
            only(&findings, Rule::AttachPartitionScan).len(),
            1,
            "{findings:?}"
        );
    }

    /// The CHECK shapes eval_const_expressions rewrites before the proof:
    /// `NOT` pushed down (negate_clause), a cast of the column to its own
    /// type dropped, a column qualified with its table, operators over
    /// constants folded, and a long `IN` list proven only by an identical
    /// one. Each `pg` is what PostgreSQL 19.0 did (`true`: it scanned,
    /// `verifying table`), measured with these tables and
    /// `client_min_messages = debug1`; `lint` is what the rule reports.
    #[test]
    fn attach_partition_scan_proves_rewritten_check_shapes() {
        let list = |from: i32, to: i32| {
            (from..=to)
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let l101 = list(1, 101);
        let id = "id integer NOT NULL";
        let range = "RANGE (id)";
        let thousands = "FOR VALUES FROM (1000) TO (2000)";
        let check =
            |c: &str| format!("ALTER TABLE measurements_new ADD CONSTRAINT bound CHECK ({c});");
        let in_list = |values: &str| check(&format!("id IN ({values})"));
        let values = |values: &str| format!("FOR VALUES IN ({values})");
        let cast_all = |type_name: &str| {
            (1..=101)
                .map(|v| format!("{v}::{type_name}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let texts = (1..=101)
            .map(|v| format!("'v{v}'"))
            .collect::<Vec<_>>()
            .join(", ");
        for (columns, key, before, bound, pg, lint) in [
            // C: NOT over comparisons and over OR / AND.
            (id, range, check("NOT (id < 1000 OR id >= 2000)"), thousands.to_owned(), false, false),
            (id, range, check("id >= 1000 AND NOT (id >= 2000)"), thousands.to_owned(), false, false),
            (id, range, check("NOT (id < 1000)"), thousands.to_owned(), true, true),
            (id, range, check("NOT (id < 1000 AND id >= 2000)"), thousands.to_owned(), true, true),
            (id, range, check("id <> 5 AND id >= 1000 AND id < 2000"), thousands.to_owned(), false, false),
            (
                "id integer",
                range,
                check("NOT (id IS NULL OR id < 1000 OR id >= 2000)"),
                thousands.to_owned(),
                false,
                false,
            ),
            ("id integer", range, check("NOT (id < 1000 OR id >= 2000)"), thousands.to_owned(), true, true),
            // A CHECK still NOT VALID proves nothing.
            (
                id,
                range,
                "ALTER TABLE measurements_new ADD CONSTRAINT bound
                     CHECK (NOT (id < 1000 OR id >= 2000)) NOT VALID;"
                    .to_owned(),
                thousands.to_owned(),
                true,
                true,
            ),
            // D: a cast to the column's own type, a qualified column.
            (id, range, check("id::integer >= 1000 AND id::integer < 2000"), thousands.to_owned(), false, false),
            (id, range, check("id::bigint >= 1000 AND id::bigint < 2000"), thousands.to_owned(), true, true),
            (
                id,
                range,
                format!(
                    "CREATE DOMAIN d_int AS integer CHECK (VALUE > 0); {}",
                    check("id::d_int >= 1000 AND id::d_int < 2000")
                ),
                thousands.to_owned(),
                true,
                true,
            ),
            // A domain without constraints is relabeled away by the
            // planner: PostgreSQL proves it.
            (
                id,
                range,
                format!(
                    "CREATE DOMAIN d_int AS integer; {}",
                    check("id::d_int >= 1000 AND id::d_int < 2000")
                ),
                thousands.to_owned(),
                false,
                false,
            ),
            (
                id,
                range,
                format!(
                    "CREATE DOMAIN d_int AS integer; CREATE DOMAIN d_d_int AS d_int; {}",
                    check("id::d_d_int >= 1000 AND id::d_d_int < 2000")
                ),
                thousands.to_owned(),
                false,
                false,
            ),
            (
                id,
                range,
                format!(
                    "CREATE DOMAIN d_int AS integer NOT NULL; {}",
                    check("id::d_int >= 1000 AND id::d_int < 2000")
                ),
                thousands.to_owned(),
                true,
                true,
            ),
            (
                id,
                range,
                format!(
                    "CREATE DOMAIN d_big AS bigint; {}",
                    check("id::d_big >= 1000 AND id::d_big < 2000")
                ),
                thousands.to_owned(),
                true,
                true,
            ),
            (
                "id text NOT NULL COLLATE \"C\"",
                "RANGE (id)",
                format!(
                    "CREATE DOMAIN d_text AS text; {}",
                    check("id::d_text >= 'a' AND id::d_text < 'b'")
                ),
                "FOR VALUES FROM ('a') TO ('b')".to_owned(),
                false,
                false,
            ),
            // A domain's own non-default collation is the cast's.
            (
                "id text NOT NULL COLLATE \"C\"",
                "RANGE (id)",
                format!(
                    "CREATE DOMAIN d_text AS text COLLATE \"POSIX\"; {}",
                    check("id::d_text >= 'a' AND id::d_text < 'b'")
                ),
                "FOR VALUES FROM ('a') TO ('b')".to_owned(),
                true,
                true,
            ),
            (
                "d date NOT NULL",
                "RANGE (d)",
                "ALTER TABLE measurements_new ADD CONSTRAINT bound
                     CHECK (d::date >= '2024-01-01' AND d::date < '2024-02-01');"
                    .to_owned(),
                "FOR VALUES FROM ('2024-01-01') TO ('2024-02-01')".to_owned(),
                false,
                false,
            ),
            (
                "id bigint NOT NULL",
                range,
                "ALTER TABLE measurements_new ADD CONSTRAINT bound
                     CHECK (id::bigint >= 1000 AND id::bigint < 2000) NOT VALID;
                 ALTER TABLE measurements_new VALIDATE CONSTRAINT bound;"
                    .to_owned(),
                thousands.to_owned(),
                false,
                false,
            ),
            (
                "id bigint NOT NULL",
                range,
                "ALTER TABLE measurements_new ADD CONSTRAINT bound
                     CHECK (measurements_new.id >= 1000 AND public.measurements_new.id < 2000) NOT VALID;
                 ALTER TABLE measurements_new VALIDATE CONSTRAINT bound;"
                    .to_owned(),
                thousands.to_owned(),
                false,
                false,
            ),
            // E: operators over constants.
            (id, range, check("id >= +1000 AND id < +2000"), thousands.to_owned(), false, false),
            (id, range, check("id >= 1000 + 0 AND id < 500 * 4"), thousands.to_owned(), false, false),
            (id, range, check("id >= 1000.0 + 0 AND id < 2000"), thousands.to_owned(), true, true),
            // Arithmetic on numeric constants, folded as the planner does.
            (
                "id numeric NOT NULL",
                range,
                check("id >= +1000.0 AND id < 2000"),
                thousands.to_owned(),
                false,
                false,
            ),
            (
                "id numeric NOT NULL",
                range,
                check("id >= 999.5 + 0.5 AND id < 4000.0 * 0.5"),
                thousands.to_owned(),
                false,
                false,
            ),
            (
                "id numeric NOT NULL",
                range,
                check("id >= 999.5 + 0.4 AND id < 2000"),
                thousands.to_owned(),
                true,
                true,
            ),
            // F: more than 100 values, proven only by the same list.
            (id, "LIST (id)", in_list(&l101), values(&l101), false, false),
            (id, "LIST (id)", in_list(&format!("101, {}", list(1, 100))), values(&l101), true, true),
            (id, "LIST (id)", in_list(&format!("1, {l101}")), values(&l101), true, true),
            (id, "LIST (id)", in_list(&list(1, 102)), values(&l101), true, true),
            (id, "LIST (id)", in_list(&format!("{l101}, NULL")), values(&l101), true, true),
            (id, "LIST (id)", in_list(&l101), values(&format!("1, {l101}")), false, false),
            ("id integer", "LIST (id)", in_list(&l101), values(&format!("{l101}, NULL")), false, false),
            (id, "LIST (id)", check(&format!("id = ANY (ARRAY[{l101}])")), values(&l101), false, false),
            ("id bigint NOT NULL", "LIST (id)", in_list(&l101), values(&l101), false, false),
            // An ARRAY[…] is typed by its elements alone: int4 elements
            // against a bigint key (int84eq over int4[]), int2 against an
            // integer key, are no equal() to the bound's array.
            (
                "id bigint NOT NULL",
                "LIST (id)",
                check(&format!("id = ANY (ARRAY[{l101}])")),
                values(&l101),
                true,
                true,
            ),
            (
                "id bigint NOT NULL",
                "LIST (id)",
                check(&format!("id = ANY (ARRAY[{}])", cast_all("bigint"))),
                values(&l101),
                false,
                false,
            ),
            (
                id,
                "LIST (id)",
                check(&format!("id = ANY (ARRAY[{}])", cast_all("int2"))),
                values(&l101),
                true,
                true,
            ),
            (
                "id text NOT NULL",
                "LIST (id)",
                check(&format!("id = ANY (ARRAY[{texts}])")),
                values(&texts),
                false,
                false,
            ),
            ("id smallint NOT NULL", "LIST (id)", in_list(&l101), values(&l101), true, true),
            (
                id,
                "LIST (id)",
                in_list(&format!("{}, 3000000000", list(1, 100))),
                values(&format!("{}, 101", list(1, 100))),
                true,
                true,
            ),
        ] {
            let reported = !attach_scans(key, columns, &before, &bound).is_empty();
            assert_eq!(reported, lint, "{columns} / {before} / {bound} (pg: {pg})");
            // A report where PostgreSQL scans is never missing.
            assert!(!pg || reported, "{before}");
        }
        // A long text list: compared by the text of each value.
        assert!(
            attach_scans(
                "LIST (id)",
                "id text NOT NULL",
                &in_list(&texts),
                &values(&texts)
            )
            .is_empty()
        );
        // equal() holds only where both arrays have the same type, typmod
        // and collation: PostgreSQL scans for a domain key, a typmod, a
        // `varchar` / `char(n)` key or a non-default collation (measured,
        // `pg` as above).
        let quoted = (1..=101)
            .map(|v| format!("'{v}'"))
            .collect::<Vec<_>>()
            .join(", ");
        for (key_type, pg) in [
            ("text", false),
            ("numeric", false),
            ("integer", false),
            ("bigint", false),
            ("varchar(10)", true),
            ("varchar", true),
            ("char(5)", true),
            ("dtext", true),
            ("dint", true),
            ("text COLLATE \"C\"", true),
            ("numeric(10,2)", true),
        ] {
            let base = format!(
                "CREATE DOMAIN dtext AS text; CREATE DOMAIN dint AS integer;
                 CREATE TABLE measurements (id {key_type} NOT NULL) PARTITION BY LIST (id);
                 CREATE TABLE measurements_new (id {key_type} NOT NULL);"
            );
            let findings = lint(
                &[
                    ("001_base.sql", &base, MigrationLint::All),
                    ("002_before.sql", &in_list(&quoted), MigrationLint::All),
                    (
                        "003_attach.sql",
                        &format!(
                            "ALTER TABLE measurements ATTACH PARTITION measurements_new {};",
                            values(&quoted)
                        ),
                        MigrationLint::All,
                    ),
                ],
                true,
                &LintOptions::default(),
            );
            assert_eq!(
                !only(&findings, Rule::AttachPartitionScan).is_empty(),
                pg,
                "{key_type}: {findings:?}"
            );
        }
        // Boolean keys as before: `CHECK (b)` proves `IN (true)`, `NOT b`
        // proves `IN (false)`.
        for (check_b, bound, scans) in [
            ("b", "true", false),
            ("NOT b", "false", false),
            ("NOT b", "true", true),
            ("NOT NOT b", "true", false),
        ] {
            assert_eq!(
                !attach_scans(
                    "LIST (b)",
                    "b boolean NOT NULL",
                    &format!(
                        "ALTER TABLE measurements_new ADD CONSTRAINT bound CHECK ({check_b});"
                    ),
                    &values(bound),
                )
                .is_empty(),
                scans,
                "{check_b}"
            );
        }
    }

    #[test]
    fn attach_partition_scan_proves_multi_column_ranges() {
        let columns = "a integer NOT NULL, b integer NOT NULL";
        // FROM (1, 0) TO (2, 0): (a > 1 OR (a = 1 AND b >= 0)) AND
        // (a < 2 OR (a = 2 AND b < 0)).
        for (check, scans) in [
            ("CHECK (a = 1 AND b >= 0)", false),
            ("CHECK (a = 1)", true),
            ("CHECK (a > 1 AND a < 2)", false),
            ("CHECK (a >= 1 AND a < 2)", true),
        ] {
            let before = format!("ALTER TABLE measurements_new ADD CONSTRAINT bound {check};");
            assert_eq!(
                !attach_scans(
                    "RANGE (a, b)",
                    columns,
                    &before,
                    "FOR VALUES FROM (1, 0) TO (2, 0)"
                )
                .is_empty(),
                scans,
                "{check}"
            );
        }
        // FROM (1, 10) TO (1, 20): a = 1 AND b >= 10 AND b < 20.
        assert!(
            attach_scans(
                "RANGE (a, b)",
                columns,
                "ALTER TABLE measurements_new ADD CONSTRAINT bound
                     CHECK (a = 1 AND b >= 10 AND b < 20);",
                "FOR VALUES FROM (1, 10) TO (1, 20)",
            )
            .is_empty()
        );
    }

    #[test]
    fn attach_partition_scan_proves_list_bounds_and_reports_hash() {
        let columns = "region text NOT NULL, id integer";
        for (check, scans) in [
            ("CHECK (region IN ('eu', 'us'))", true),
            ("CHECK (region = 'eu')", false),
            ("CHECK (region IN ('eu'))", false),
            ("CHECK (region <> 'us')", true),
        ] {
            let before = format!("ALTER TABLE measurements_new ADD CONSTRAINT bound {check};");
            assert_eq!(
                !attach_scans(
                    "LIST (region)",
                    columns,
                    &before,
                    "FOR VALUES IN ('eu', 'br')"
                )
                .is_empty(),
                scans,
                "{check}"
            );
        }
        // A list with NULL: `region IS NULL OR region = ANY (…)`.
        assert!(
            attach_scans(
                "LIST (id)",
                "id integer",
                "ALTER TABLE measurements_new ADD CONSTRAINT bound CHECK (id IN (1, 2));",
                "FOR VALUES IN (1, 2, NULL)",
            )
            .is_empty()
        );
        // No CHECK implies a hash bound.
        let found = attach_scans(
            "HASH (id)",
            "id integer NOT NULL",
            "ALTER TABLE measurements_new ADD CONSTRAINT bound CHECK (id >= 0);",
            "FOR VALUES WITH (MODULUS 2, REMAINDER 0)",
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn attach_partition_scan_reports_the_default_partition_scan() {
        let findings = lint(
            &[
                (
                    "001_base.sql",
                    "CREATE TABLE measurements (id integer NOT NULL) PARTITION BY RANGE (id);
                     CREATE TABLE measurements_other PARTITION OF measurements DEFAULT;
                     CREATE TABLE measurements_new (id integer NOT NULL
                         CHECK (id >= 1000 AND id < 2000));",
                    MigrationLint::All,
                ),
                (
                    "002_attach.sql",
                    "ALTER TABLE measurements ATTACH PARTITION measurements_new \
                     FOR VALUES FROM (1000) TO (2000);",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::AttachPartitionScan);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            found[0].finding.message,
            "ATTACH PARTITION scans every row of the default partition \
             public.measurements_other under an ACCESS EXCLUSIVE lock, for rows that belong to \
             public.measurements_new"
        );
    }

    /// A default partition's constraint, the negation of its siblings',
    /// proven from the CHECK of the table attached as the default (case
    /// A), and a new partition's bound refuted by an existing default's
    /// CHECK (case B). Each `scans` is what PostgreSQL 19.0 did, measured
    /// with these migrations and `client_min_messages = debug1`: `implied
    /// by existing constraints` for the table, or a scan.
    #[test]
    fn attach_partition_scan_proves_the_default_partition_from_checks() {
        let messages = |files: &[&str]| -> Vec<String> {
            let names: Vec<String> = (1..=files.len()).map(|i| format!("{i:03}.sql")).collect();
            let files: Vec<(&str, &str, MigrationLint)> = names
                .iter()
                .zip(files)
                .map(|(name, sql)| (name.as_str(), *sql, MigrationLint::All))
                .collect();
            let findings = lint(&files, true, &LintOptions::default());
            only(&findings, Rule::AttachPartitionScan)
                .iter()
                .map(|found| found.finding.message.clone())
                .collect()
        };
        let attach_default = |table: &str| {
            format!(
                "ATTACH PARTITION scans every row of public.{table} under an ACCESS EXCLUSIVE \
                 lock to check it fits the partition bound"
            )
        };
        // A: attaching the default.
        let a = "CREATE TABLE p (id int NOT NULL, v text) PARTITION BY RANGE (id);
                 CREATE TABLE other PARTITION OF p FOR VALUES FROM (0) TO (10);
                 CREATE TABLE c (id int NOT NULL, v text);";
        let attach = "ALTER TABLE p ATTACH PARTITION c DEFAULT;";
        let check = "ALTER TABLE c ADD CONSTRAINT bound CHECK (id >= 100);";
        let a1 = format!("{a} {check}");
        let a1_sibling = format!(
            "{a} CREATE TABLE other2 PARTITION OF p FOR VALUES FROM (100) TO (200); {check}"
        );
        let a1_nullable = format!("{} {check}", a.replace("int NOT NULL", "int"));
        for (files, scans) in [
            (vec![a1.as_str(), attach], false),
            (vec![a, attach], true),
            (vec![a1_sibling.as_str(), attach], true),
            (vec![a1_nullable.as_str(), attach], false),
        ] {
            let found = messages(&files);
            assert_eq!(
                found.contains(&attach_default("c")),
                scans,
                "{files:?}: {found:?}"
            );
        }
        let m = "CREATE TABLE m (id bigint NOT NULL, v text) PARTITION BY RANGE (id);
                 CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (1000);
                 CREATE TABLE mdef (id bigint NOT NULL, v text);";
        let not_valid =
            "ALTER TABLE mdef ADD CONSTRAINT mdef_b CHECK (id < 0 OR id >= 1000) NOT VALID;";
        let validate = "ALTER TABLE mdef VALIDATE CONSTRAINT mdef_b;";
        let attach_m = "ALTER TABLE m ATTACH PARTITION mdef DEFAULT;";
        assert!(messages(&[m, not_valid, validate, attach_m]).is_empty());
        assert_eq!(
            messages(&[m, not_valid, attach_m]),
            vec![attach_default("mdef")]
        );
        // A list key: the key is none of the siblings' values.
        let list = |siblings: &str| {
            format!(
                "CREATE TABLE p (id int NOT NULL, v text) PARTITION BY LIST (id);
                 CREATE TABLE c (id int NOT NULL, v text);
                 ALTER TABLE c ADD CONSTRAINT bound CHECK (id >= 200);
                 {siblings}"
            )
        };
        let values = |from: i32, to: i32| {
            (from..=to)
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        for (siblings, scans) in [
            (
                "CREATE TABLE other PARTITION OF p FOR VALUES IN (1, 2, 3);".to_owned(),
                false,
            ),
            (
                "CREATE TABLE other PARTITION OF p FOR VALUES IN (1);".to_owned(),
                false,
            ),
            (
                "CREATE TABLE other PARTITION OF p FOR VALUES IN (1, 2, NULL);".to_owned(),
                false,
            ),
            (
                "CREATE TABLE other PARTITION OF p FOR VALUES IN (1, 2, 3, 250);".to_owned(),
                true,
            ),
            (
                format!(
                    "CREATE TABLE other PARTITION OF p FOR VALUES IN ({});
                     CREATE TABLE other2 PARTITION OF p FOR VALUES IN ({});",
                    values(1, 60),
                    values(61, 101)
                ),
                true,
            ),
        ] {
            let found = messages(&[&list(&siblings), attach]);
            assert_eq!(
                found.contains(&attach_default("c")),
                scans,
                "{siblings}: {found:?}"
            );
        }
        // A parent that is itself its parent's default: the grandparent's
        // other partitions are excluded too.
        let g = |check: &str, bound: &str| {
            [
                format!(
                    "CREATE TABLE g (id int NOT NULL) PARTITION BY RANGE (id);
                     CREATE TABLE g1 PARTITION OF g FOR VALUES FROM (0) TO (10);
                     CREATE TABLE p PARTITION OF g DEFAULT PARTITION BY RANGE (id);
                     CREATE TABLE c (id int NOT NULL);
                     ALTER TABLE c ADD CONSTRAINT bound CHECK ({check});"
                ),
                format!("ALTER TABLE p ATTACH PARTITION c FOR VALUES {bound};"),
            ]
        };
        let [base, attach_g] = g("id >= 100 AND id < 200", "FROM (100) TO (200)");
        assert!(messages(&[&base, &attach_g]).is_empty());
        let [base, attach_g] = g("id >= 0 AND id < 200", "FROM (0) TO (200)");
        assert_eq!(messages(&[&base, &attach_g]), vec![attach_default("c")]);

        // B: a new partition next to a default whose CHECK excludes it.
        let b = "CREATE TABLE m (id bigint NOT NULL, v text) PARTITION BY RANGE (id);
                 CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (1000);
                 CREATE TABLE mdef PARTITION OF m DEFAULT;";
        let not_valid = "ALTER TABLE mdef ADD CONSTRAINT mdef_b CHECK (id < 1000) NOT VALID;";
        let create = "CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (1000) TO (2000);";
        let default_scan = |verb: &str, new: &str| {
            format!(
                "{verb} scans every row of the default partition public.mdef under an ACCESS \
                 EXCLUSIVE lock, for rows that belong to {new}"
            )
        };
        let created = default_scan("CREATE TABLE … PARTITION OF", "m2");
        assert!(messages(&[b, not_valid, validate, create]).is_empty());
        assert_eq!(messages(&[b, create]), vec![created.clone()]);
        assert_eq!(messages(&[b, not_valid, create]), vec![created]);
        // B2: ATTACH with a bound: no scan of mdef, but m2 has no CHECK.
        let standalone = format!("{b} CREATE TABLE m2 (id bigint NOT NULL, v text);");
        let attach_m2 = "ALTER TABLE m ATTACH PARTITION m2 FOR VALUES FROM (1000) TO (2000);";
        assert_eq!(
            messages(&[&standalone, not_valid, validate, attach_m2]),
            vec![attach_default("m2")]
        );
        assert_eq!(
            messages(&[&standalone, attach_m2]),
            vec![
                attach_default("m2"),
                default_scan("ATTACH PARTITION", "public.m2")
            ]
        );
        // B3: a partitioned default, each of its partitions with the CHECK.
        let b3 = "CREATE TABLE m (id bigint NOT NULL, v text) PARTITION BY RANGE (id);
                  CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (1000);
                  CREATE TABLE mdef PARTITION OF m DEFAULT PARTITION BY RANGE (id);
                  CREATE TABLE mdef_lo PARTITION OF mdef FOR VALUES FROM (MINVALUE) TO (0);
                  CREATE TABLE mdef_hi PARTITION OF mdef FOR VALUES FROM (0) TO (MAXVALUE);";
        let lo = "ALTER TABLE mdef_lo ADD CONSTRAINT b CHECK (id < 1000);";
        let hi = "ALTER TABLE mdef_hi ADD CONSTRAINT b CHECK (id < 1000);";
        assert!(messages(&[b3, &format!("{lo} {hi}"), create]).is_empty());
        assert_eq!(messages(&[b3, lo, create]).len(), 1);
        // A list key: the default's CHECK excludes the new values.
        let bl = "CREATE TABLE m (id int NOT NULL, v text) PARTITION BY LIST (id);
                  CREATE TABLE m1 PARTITION OF m FOR VALUES IN (1, 2);
                  CREATE TABLE mdef PARTITION OF m DEFAULT;";
        let create_l = "CREATE TABLE m2 PARTITION OF m FOR VALUES IN (5, 6);";
        for (check, scans) in [
            ("id NOT IN (5, 6)", false),
            ("id < 5", false),
            ("id <> 5 AND id <> 6", false),
            ("id < 6", true),
        ] {
            let check = format!("ALTER TABLE mdef ADD CONSTRAINT b CHECK ({check});");
            assert_eq!(
                !messages(&[bl, &check, create_l]).is_empty(),
                scans,
                "{check}"
            );
        }
    }

    #[test]
    fn attach_partition_scan_follows_partitioned_tables_and_ancestors() {
        // A partitioned table to attach, whose partitions each carry the
        // check: PostgreSQL checks the partitions, and each is implied.
        let findings = lint(
            &[
                (
                    "001_base.sql",
                    "CREATE TABLE measurements (id integer NOT NULL, at date) PARTITION BY RANGE (id);
                     CREATE TABLE measurements_new (id integer NOT NULL, at date)
                         PARTITION BY RANGE (at);
                     CREATE TABLE measurements_new_1 PARTITION OF measurements_new
                         FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
                     ALTER TABLE measurements_new_1 ADD CONSTRAINT bound
                         CHECK (id >= 1000 AND id < 2000);",
                    MigrationLint::All,
                ),
                (
                    "002_attach.sql",
                    "ALTER TABLE measurements ATTACH PARTITION measurements_new \
                     FOR VALUES FROM (1000) TO (2000);",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::AttachPartitionScan).is_empty(),
            "{findings:?}"
        );
        // A sub-partition must also satisfy its parent's own bound.
        let base = "CREATE TABLE m (id integer NOT NULL, kind text NOT NULL)
                        PARTITION BY RANGE (id);
                    CREATE TABLE m_1 PARTITION OF m FOR VALUES FROM (0) TO (100)
                        PARTITION BY LIST (kind);
                    CREATE TABLE m_1_new (id integer NOT NULL, kind text NOT NULL);";
        for (check, scans) in [
            ("CHECK (kind = 'a')", true),
            ("CHECK (kind = 'a' AND id >= 0 AND id < 100)", false),
        ] {
            let findings = lint(
                &[
                    (
                        "001_base.sql",
                        &format!("{base} ALTER TABLE m_1_new ADD CONSTRAINT bound {check};"),
                        MigrationLint::All,
                    ),
                    (
                        "002_attach.sql",
                        "ALTER TABLE m_1 ATTACH PARTITION m_1_new FOR VALUES IN ('a');",
                        MigrationLint::All,
                    ),
                ],
                true,
                &LintOptions::default(),
            );
            assert_eq!(
                !only(&findings, Rule::AttachPartitionScan).is_empty(),
                scans,
                "{check}: {findings:?}"
            );
        }
    }

    #[test]
    fn attach_partition_scan_ignores_a_new_table() {
        let findings = lint(
            &[
                ("001_base.sql", PARTITIONED, MigrationLint::All),
                (
                    "002_attach.sql",
                    "CREATE TABLE measurements_2 (id integer, at timestamp);
                     ALTER TABLE measurements ATTACH PARTITION measurements_2 \
                     FOR VALUES FROM (200) TO (300);",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::AttachPartitionScan).is_empty(),
            "{findings:?}"
        );
    }

    // ── table_without_primary_key ────────────────────────────────────────────────

    #[test]
    fn table_without_primary_key_reports_tables_without_one() {
        let text = "CREATE TABLE events (id integer, at timestamptz);
                    CREATE TABLE later (id integer);
                    ALTER TABLE later ADD PRIMARY KEY (id);
                    CREATE TEMP TABLE scratch (id integer);
                    CREATE TABLE logs (id integer) PARTITION BY RANGE (id);
                    CREATE TABLE logs_1 PARTITION OF logs FOR VALUES FROM (0) TO (10);
                    CREATE TABLE keyed (id integer PRIMARY KEY);
                    CREATE TABLE keyed_child (extra integer) INHERITS (keyed);";
        let findings = lint(
            &[("001_all.sql", text, MigrationLint::All)],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::TableWithoutPrimaryKey);
        let spans: Vec<&str> = found
            .iter()
            .map(|f| &text[f.finding.span.clone()])
            .collect();
        assert_eq!(
            spans,
            [
                "CREATE TABLE events (id integer, at timestamptz)",
                "CREATE TABLE logs (id integer) PARTITION BY RANGE (id)",
                "CREATE TABLE keyed_child (extra integer) INHERITS (keyed)",
            ],
            "{findings:?}"
        );
        assert_eq!(found[0].finding.message, "public.events has no primary key");
        assert_eq!(found[0].finding.severity, Severity::Warning);
    }

    #[test]
    fn table_without_primary_key_points_schema_only_files_at_a_new_migration() {
        let findings = lint(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                (
                    "002_unchanged.sql",
                    "CREATE TABLE events (id integer);",
                    MigrationLint::SchemaOnly,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::TableWithoutPrimaryKey);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(found[0].file, 1);
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some(
                "in a new migration, CREATE UNIQUE INDEX CONCURRENTLY on the key, then ADD PRIMARY KEY USING INDEX"
            )
        );
        let findings = lint(
            &[(
                "001_all.sql",
                "-- typedpg-lint: allow(table_without_primary_key)\nCREATE TABLE events (id integer);",
                MigrationLint::All,
            )],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::TableWithoutPrimaryKey).is_empty(),
            "{findings:?}"
        );
    }

    // ── unvalidated_constraint ───────────────────────────────────────────────

    #[test]
    fn unvalidated_constraint_reports_constraints_left_not_valid() {
        let text = "CREATE TABLE users (id integer PRIMARY KEY, email text);
                    CREATE TABLE posts (id integer PRIMARY KEY, author_id integer, title text);
                    ALTER TABLE users ADD CONSTRAINT users_email_nn CHECK (email IS NOT NULL) NOT VALID;
                    ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) REFERENCES users (id) NOT VALID;
                    ALTER TABLE posts ADD CONSTRAINT posts_title_nn NOT NULL title NOT VALID;
                    ALTER TABLE posts ADD CONSTRAINT posts_title_check CHECK (title <> '') NOT ENFORCED;
                    ALTER TABLE posts ADD CONSTRAINT posts_deferred FOREIGN KEY (author_id) REFERENCES users (id) DEFERRABLE INITIALLY DEFERRED;";
        let findings = lint(
            &[("001_all.sql", text, MigrationLint::All)],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::UnvalidatedConstraint);
        let spans: Vec<&str> = found
            .iter()
            .map(|f| &text[f.finding.span.clone()])
            .collect();
        assert_eq!(
            spans,
            [
                "ALTER TABLE users ADD CONSTRAINT users_email_nn CHECK (email IS NOT NULL) NOT VALID",
                "ALTER TABLE posts ADD CONSTRAINT posts_author_fk FOREIGN KEY (author_id) REFERENCES users (id) NOT VALID",
                "ALTER TABLE posts ADD CONSTRAINT posts_title_nn NOT NULL title NOT VALID",
            ],
            "{findings:?}"
        );
        assert_eq!(found[0].finding.severity, Severity::Warning);
        assert_eq!(
            found[0].finding.message,
            "constraint users_email_nn on table public.users is NOT VALID: typedpg \
             doesn't rely on it until it is validated"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some(
                "ALTER TABLE public.users VALIDATE CONSTRAINT users_email_nn; VALIDATE \
                 CONSTRAINT takes a SHARE UPDATE EXCLUSIVE lock, which doesn't block \
                 reads or writes"
            )
        );
        assert!(found[0].finding.fix.is_empty());
    }

    #[test]
    fn unvalidated_constraint_disappears_after_validate() {
        let findings = lint(
            &[
                (
                    "001_add.sql",
                    "CREATE TABLE t (id integer PRIMARY KEY, x integer);
                     ALTER TABLE t ADD CONSTRAINT t_x CHECK (x IS NOT NULL) NOT VALID;",
                    MigrationLint::All,
                ),
                (
                    "002_validate.sql",
                    "ALTER TABLE t VALIDATE CONSTRAINT t_x;",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::UnvalidatedConstraint).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn unvalidated_constraint_quotes_odd_names() {
        let text = "CREATE TABLE \"My Table\" (id integer PRIMARY KEY, \"odd col\" integer);
                    ALTER TABLE \"My Table\" ADD CONSTRAINT \"odd \"\"name\"\"\" CHECK (\"odd col\" IS NOT NULL) NOT VALID;";
        let findings = lint(
            &[("001_all.sql", text, MigrationLint::All)],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::UnvalidatedConstraint);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            found[0].finding.message,
            "constraint \"odd \"\"name\"\"\" on table public.\"My Table\" is NOT VALID: \
             typedpg doesn't rely on it until it is validated"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some(
                "ALTER TABLE public.\"My Table\" VALIDATE CONSTRAINT \"odd \"\"name\"\"\"; \
                 VALIDATE CONSTRAINT takes a SHARE UPDATE EXCLUSIVE lock, which doesn't \
                 block reads or writes"
            )
        );
    }

    #[test]
    fn unvalidated_constraint_reports_a_partitioned_parent_once_and_honors_allow() {
        let text = "CREATE TABLE p (id integer PRIMARY KEY, x integer) PARTITION BY RANGE (id);
                    CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (100);
                    ALTER TABLE p ADD CONSTRAINT p_x CHECK (x IS NOT NULL) NOT VALID;";
        let findings = lint(
            &[("001_all.sql", text, MigrationLint::All)],
            true,
            &LintOptions::default(),
        );
        assert_eq!(
            only(&findings, Rule::UnvalidatedConstraint).len(),
            1,
            "{findings:?}"
        );
        let findings = lint(
            &[(
                "001_all.sql",
                "CREATE TABLE t (id integer PRIMARY KEY, x integer);\n-- typedpg-lint: allow(unvalidated_constraint)\nALTER TABLE t ADD CONSTRAINT t_x CHECK (x IS NOT NULL) NOT VALID;",
                MigrationLint::All,
            )],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::UnvalidatedConstraint).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn unvalidated_constraint_reports_a_domain_constraint_left_not_valid() {
        let text = "CREATE DOMAIN dnn AS text;
                    CREATE TABLE t (x dnn, PRIMARY KEY (x));
                    ALTER DOMAIN dnn ADD CONSTRAINT dc CHECK (VALUE IS NOT NULL) NOT VALID;
                    CREATE TABLE t2 (x int, y int);
                    ALTER TABLE t2 ADD CONSTRAINT c CHECK (x > 0) NOT VALID;";
        let findings = lint(
            &[("001_all.sql", text, MigrationLint::All)],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::UnvalidatedConstraint);
        let spans: Vec<&str> = found
            .iter()
            .map(|f| &text[f.finding.span.clone()])
            .collect();
        assert_eq!(
            spans,
            [
                "ALTER DOMAIN dnn ADD CONSTRAINT dc CHECK (VALUE IS NOT NULL) NOT VALID",
                "ALTER TABLE t2 ADD CONSTRAINT c CHECK (x > 0) NOT VALID",
            ],
            "{findings:?}"
        );
        assert_eq!(
            found[0].finding.message,
            "constraint dc on domain public.dnn is NOT VALID: typedpg doesn't rely on it \
             until it is validated"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some(
                "ALTER DOMAIN public.dnn VALIDATE CONSTRAINT dc; checks every column of the \
                 domain under a SHARE lock, blocking writes to their tables: run it while they \
                 are small, or put the CHECK on each column instead (NOT VALID, then VALIDATE \
                 CONSTRAINT in a later migration)"
            )
        );
    }

    #[test]
    fn unvalidated_constraint_ignores_validated_domain_constraints() {
        let findings = lint(
            &[
                (
                    "001_add.sql",
                    "CREATE DOMAIN checked AS int CHECK (VALUE > 0);
                     CREATE DOMAIN required AS int NOT NULL;
                     CREATE DOMAIN set_required AS int;
                     ALTER DOMAIN set_required SET NOT NULL;
                     CREATE DOMAIN added AS int;
                     ALTER DOMAIN added ADD CONSTRAINT added_positive CHECK (VALUE > 0);
                     CREATE DOMAIN later AS int;
                     ALTER DOMAIN later ADD CONSTRAINT later_positive CHECK (VALUE > 0) NOT VALID;
                     CREATE DOMAIN allowed AS int;
                     -- typedpg-lint: allow(unvalidated_constraint)
                     ALTER DOMAIN allowed ADD CONSTRAINT allowed_positive CHECK (VALUE > 0) NOT VALID;",
                    MigrationLint::All,
                ),
                (
                    "002_validate.sql",
                    "ALTER DOMAIN later VALIDATE CONSTRAINT later_positive;",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::UnvalidatedConstraint).is_empty(),
            "{findings:?}"
        );
    }

    // ── policy_without_rls / rls_without_policy ────────────────────────────

    #[test]
    fn policy_without_rls_reports_policies_on_a_table_without_rls() {
        let text = "CREATE TABLE notes (id integer PRIMARY KEY, owner text);
                    CREATE POLICY notes_owner ON notes USING (owner = current_user);
                    CREATE POLICY notes_read ON notes FOR SELECT USING (true);";
        let findings = lint(
            &[("001_all.sql", text, MigrationLint::All)],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::PolicyWithoutRls);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(found[0].finding.severity, Severity::Error);
        assert_eq!(
            &text[found[0].finding.span.clone()],
            "CREATE POLICY notes_owner ON notes USING (owner = current_user)"
        );
        assert_eq!(
            found[0].finding.message,
            "policies notes_owner, notes_read on public.notes do nothing: row-level security is \
             not enabled on the table"
        );
        assert_eq!(
            found[0].finding.help.as_deref(),
            Some("ALTER TABLE public.notes ENABLE ROW LEVEL SECURITY")
        );
        let findings = lint(
            &[(
                "001_all.sql",
                &format!("{text} ALTER TABLE notes ENABLE ROW LEVEL SECURITY;"),
                MigrationLint::All,
            )],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::PolicyWithoutRls).is_empty(),
            "{findings:?}"
        );
        assert!(
            only(&findings, Rule::RlsWithoutPolicy).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn rls_without_policy_reports_rls_without_a_policy() {
        let text = "CREATE TABLE notes (id integer PRIMARY KEY);
                    ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
                    CREATE TABLE secrets (id integer PRIMARY KEY);
                    ALTER TABLE secrets ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY;";
        let findings = lint(
            &[("001_all.sql", text, MigrationLint::All)],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::RlsWithoutPolicy);
        assert_eq!(found.len(), 2, "{findings:?}");
        assert_eq!(found[0].finding.severity, Severity::Error);
        assert_eq!(
            &text[found[0].finding.span.clone()],
            "ALTER TABLE notes ENABLE ROW LEVEL SECURITY"
        );
        assert_eq!(
            found[0].finding.message,
            "row-level security is enabled on public.notes, which has no policy: every role but \
             its owner, superusers and BYPASSRLS roles sees no rows and can write none"
        );
        assert!(
            found[1]
                .finding
                .message
                .contains("every role but superusers and BYPASSRLS roles"),
            "{found:?}"
        );
        // Disabled again: nothing to report.
        let findings = lint(
            &[(
                "001_all.sql",
                "CREATE TABLE notes (id integer PRIMARY KEY);
                 ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
                 ALTER TABLE notes DISABLE ROW LEVEL SECURITY;",
                MigrationLint::All,
            )],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::RlsWithoutPolicy).is_empty(),
            "{findings:?}"
        );
    }

    // ── Code the analyzer can't follow ───────────────────────────────────
    //
    // A statement running code whose effect on what typedpg reads can't be
    // followed fails the migration (the analyzer's error, as `sql!`'s),
    // whatever the lint mode: there is no warning to suppress.

    const GROUPS_INIT: &str = "CREATE TABLE machines (db_role text);
        CREATE ROLE old_group NOLOGIN;
        GRANT SELECT ON machines TO old_group;";

    /// The two `DO` blocks of issue #329: one copies a group's table
    /// privileges to another, one adds roles read from a table to it.
    const GROUPS: &str = "CREATE ROLE new_group NOLOGIN;
DO $$
DECLARE
  grant_ record;
BEGIN
  FOR grant_ IN
    SELECT c.oid::regclass::text AS object, a.privilege_type AS privilege
      FROM pg_class AS c, aclexplode(c.relacl) AS a
     WHERE a.grantee = (SELECT oid FROM pg_roles WHERE rolname = 'old_group')
  LOOP
    EXECUTE format('GRANT %s ON %s TO new_group', grant_.privilege, grant_.object);
  END LOOP;
END
$$;
DO $$
DECLARE
  m record;
BEGIN
  FOR m IN SELECT db_role FROM machines WHERE db_role IS NOT NULL LOOP
    EXECUTE format('GRANT new_group TO %I', m.db_role);
  END LOOP;
END
$$;
";

    /// Lint `sql` as `migrations/0002_groups.sql` on top of
    /// [`GROUPS_INIT`], expecting the migration to fail: the failure's
    /// message, as `lint_migrations` reports it. `code` is how the error
    /// names the code, `what` what it may do.
    #[track_caller]
    fn groups_fail(sql: &str, lint_mode: MigrationLint, code: &str, what: &str) -> String {
        let files: Vec<MigrationFile> = [
            ("migrations/0001_init.sql", GROUPS_INIT, MigrationLint::All),
            ("migrations/0002_groups.sql", sql, lint_mode),
        ]
        .into_iter()
        .map(|(path, sql, lint)| MigrationFile {
            path: path.to_owned(),
            sql: sql.to_owned(),
            lint,
        })
        .collect();
        let Err(err) = lint_migrations(&files, true, &LintOptions::default()) else {
            panic!("the migration must fail: {sql}");
        };
        let err = err.to_string();
        assert!(
            err.starts_with(&format!(
                "typedpg can't follow what {code} does to the schema: {what}. Rewrite it as \
                 plain statements typedpg can follow; if this migration has already run, \
                 rewrite it equivalently and record it without running it: `cargo typedpg \
                 migrate accept 0002_groups` (`npx typedpg migrate accept 0002_groups`)"
            )),
            "{err}"
        );
        err
    }

    const PRIVILEGES: &str = "it may grant or revoke privileges";

    /// What [`groups_fail`] expects of code that may run anything: text
    /// pasted unquoted into an `EXECUTE`.
    const ANY_STRUCTURE: &str = "it may create, alter or drop tables, types, routines, \
                                 triggers or other objects, or run statements of a kind \
                                 typedpg can't tell";

    #[test]
    fn a_do_block_that_may_grant_privileges_fails_the_lint() {
        // The first block of issue #329 copies privileges in a loop over
        // the catalog: the statement fails, naming what it may do. It
        // pastes the privilege and the object in unquoted (`%s`): that
        // text may run anything, not only a grant.
        groups_fail(GROUPS, MigrationLint::All, "this DO block", ANY_STRUCTURE);
    }

    #[test]
    fn code_the_analyzer_follows_lints() {
        let sql = "CREATE ROLE new_group NOLOGIN;
             DO $$
             BEGIN
               IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'reader') THEN
                 CREATE ROLE reader;
               END IF;
               EXECUTE 'GRANT SELECT ON machines TO new_group';
               GRANT new_group TO reader;
             END
             $$;
             DO $$
             DECLARE
               name text;
             BEGIN
               FOREACH name IN ARRAY ARRAY['reader'] LOOP
                 EXECUTE format('GRANT new_group TO %I', name);
               END LOOP;
               FOR i IN 1..2 LOOP
                 EXECUTE format('GRANT INSERT ON %I TO new_group', 'machines');
               END LOOP;
             END
             $$;";
        // No failure: every statement's effect is followed exactly.
        let findings = lint(
            &[
                ("migrations/0001_init.sql", GROUPS_INIT, MigrationLint::All),
                ("migrations/0002_groups.sql", sql, MigrationLint::All),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            findings
                .iter()
                .all(|f| !f.finding.message.contains("can't follow")),
            "{findings:#?}"
        );
    }

    #[test]
    fn an_allow_comment_does_not_suppress_unfollowable_code() {
        // An allow comment suppresses a lint finding, not a migration the
        // analyzer cannot apply.
        let sql = GROUPS.replacen(
            "DO $$",
            "-- typedpg-lint: allow(create_index_blocking)\nDO $$",
            1,
        );
        groups_fail(&sql, MigrationLint::All, "this DO block", ANY_STRUCTURE);
    }

    #[test]
    fn unfollowable_code_fails_even_in_deployed_migrations() {
        // Schema-only (unchanged since `--previous-deployment`) and
        // skipped files are still applied to build the schema: code whose
        // effect can't be followed fails there too.
        for mode in [MigrationLint::SchemaOnly, MigrationLint::None] {
            groups_fail(GROUPS, mode, "this DO block", ANY_STRUCTURE);
        }
    }

    #[test]
    fn a_function_a_select_calls_fails_the_lint() {
        let sql = "CREATE ROLE app NOLOGIN;
             CREATE FUNCTION grant_machines() RETURNS void LANGUAGE plpgsql AS $$
             DECLARE
               m record;
             BEGIN
               FOR m IN SELECT db_role FROM machines LOOP
                 EXECUTE format('GRANT SELECT ON machines TO %I', m.db_role);
               END LOOP;
             END
             $$;
             SELECT grant_machines();";
        groups_fail(
            sql,
            MigrationLint::All,
            "the code this statement runs",
            PRIVILEGES,
        );
    }

    #[test]
    fn code_that_may_change_the_schemas_structure_fails_the_lint() {
        // Statements of a kind it can't tell: not a finding, the migration
        // fails (as `cargo typedpg` / `sql!` do).
        let files: Vec<MigrationFile> = [
            ("migrations/0001_init.sql", GROUPS_INIT),
            (
                "migrations/0002_groups.sql",
                "CREATE PROCEDURE run_all() LANGUAGE plpgsql AS $$
                 DECLARE
                   m record;
                 BEGIN
                   FOR m IN SELECT db_role FROM machines LOOP
                     EXECUTE m.db_role;
                   END LOOP;
                 END
                 $$;
                 CALL run_all();",
            ),
        ]
        .into_iter()
        .map(|(path, sql)| MigrationFile {
            path: path.to_owned(),
            sql: sql.to_owned(),
            lint: MigrationLint::All,
        })
        .collect();
        let Err(err) = lint_migrations(&files, true, &LintOptions::default()) else {
            panic!("the migration must fail");
        };
        let err = err.to_string();
        assert!(
            err.starts_with(
                "typedpg can't follow what the procedure this CALL runs does to the schema: it \
                 may create, alter or drop tables, types, routines, triggers or other objects, \
                 or run statements of a kind typedpg can't tell. Rewrite it as plain statements \
                 typedpg can follow; if this migration has already run, rewrite it equivalently \
                 and record it without running it: `cargo typedpg migrate accept 0002_groups` \
                 (`npx typedpg migrate accept 0002_groups`)"
            ),
            "{err}"
        );
    }

    #[test]
    fn code_run_per_row_or_out_of_sight_fails_the_lint() {
        // Each migration grants to `app` through code the analyzer doesn't
        // run: a function called per row, one performed in a loop over
        // rows, a SECURITY DEFINER one, a trigger a write fires, an event
        // trigger a DDL statement fires. The statement running it fails.
        const GRANT: &str = "EXECUTE format('GRANT SELECT ON %s TO app', 'machines');";
        let function = |options: &str| {
            format!(
                "CREATE ROLE app NOLOGIN;
                 CREATE FUNCTION grant_to(name text) RETURNS void LANGUAGE plpgsql {options}
                 AS $$ BEGIN {GRANT} END $$;"
            )
        };
        let cases: Vec<(String, &str)> = vec![
            (
                format!("{}\nSELECT grant_to(db_role) FROM machines;", function("")),
                "the code this statement runs",
            ),
            (
                format!(
                    "{}\nDO $$
                     DECLARE m record;
                     BEGIN
                       FOR m IN SELECT db_role FROM machines LOOP
                         PERFORM grant_to(m.db_role);
                       END LOOP;
                     END $$;",
                    function("")
                ),
                "this DO block",
            ),
            (
                format!(
                    "{}\nSELECT grant_to('x');",
                    function("SECURITY DEFINER SET search_path = public")
                ),
                "the code this statement runs",
            ),
            (
                format!(
                    "CREATE ROLE app NOLOGIN;
                     CREATE FUNCTION on_insert() RETURNS trigger LANGUAGE plpgsql
                     AS $$ BEGIN {GRANT} RETURN NEW; END $$;
                     CREATE TRIGGER grant_on_insert AFTER INSERT ON machines
                       FOR EACH ROW EXECUTE FUNCTION on_insert();
                     INSERT INTO machines VALUES ('reader');"
                ),
                "the code this statement runs",
            ),
            (
                format!(
                    "CREATE ROLE app NOLOGIN;
                     CREATE FUNCTION on_ddl() RETURNS event_trigger LANGUAGE plpgsql
                     AS $$ BEGIN {GRANT} END $$;
                     CREATE EVENT TRIGGER grant_on_ddl ON ddl_command_end
                       EXECUTE FUNCTION on_ddl();
                     CREATE TABLE hits (id int);"
                ),
                "the code this statement runs",
            ),
        ];
        for (sql, code) in &cases {
            groups_fail(sql, MigrationLint::All, code, PRIVILEGES);
        }
    }

    #[test]
    fn code_a_statement_reaches_indirectly_fails_the_lint() {
        // An aggregate's transition function, a column default.
        const FUNCTION: &str = "CREATE ROLE app NOLOGIN;
            CREATE FUNCTION grant_to(n text) RETURNS text LANGUAGE plpgsql AS $$
            BEGIN EXECUTE format('GRANT SELECT ON machines TO %I', n); RETURN n; END $$;";
        let cases = [
            format!(
                "{FUNCTION}
                 CREATE FUNCTION sf(s text, n text) RETURNS text LANGUAGE sql
                   AS $$ SELECT grant_to(n) $$;
                 CREATE AGGREGATE agg(text) (sfunc = sf, stype = text);
                 SELECT agg(db_role) FROM machines;"
            ),
            format!(
                "{FUNCTION}
                 CREATE TABLE log (n text, d text DEFAULT grant_to('app'));
                 INSERT INTO log (n) SELECT db_role FROM machines;"
            ),
        ];
        for sql in &cases {
            groups_fail(
                sql,
                MigrationLint::All,
                "the code this statement runs",
                PRIVILEGES,
            );
        }
    }

    #[test]
    fn benign_code_run_out_of_sight_lints_and_row_security_code_fails() {
        // A trigger refreshing a materialized view or truncating a staging
        // table, `ON COMMIT DROP` temporary tables created per row, a
        // DELETE trigger an INSERT doesn't fire: nothing reaches what
        // typedpg reads, and the migration lints. An event trigger
        // enabling row-level security on every new table changes what
        // role checks read: the statement creating the table fails. It
        // pastes the object's identity in unquoted (`%s`): that text may
        // run anything, not only an ALTER TABLE.
        const BENIGN: &str = "CREATE MATERIALIZED VIEW counts AS SELECT count(*) FROM machines;
             CREATE TABLE staging (id int);
             CREATE FUNCTION refresh() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN REFRESH MATERIALIZED VIEW counts; TRUNCATE staging; RETURN NULL; END $$;
             CREATE TRIGGER refresh AFTER INSERT ON machines
               FOR EACH STATEMENT EXECUTE FUNCTION refresh();
             CREATE FUNCTION on_delete() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN EXECUTE format('GRANT SELECT ON machines TO %I', OLD.db_role); RETURN OLD; END $$;
             CREATE TRIGGER on_delete AFTER DELETE ON machines
               FOR EACH ROW EXECUTE FUNCTION on_delete();
             INSERT INTO machines VALUES ('reader');
             CREATE FUNCTION scratch(n text) RETURNS text LANGUAGE plpgsql AS $$
             BEGIN CREATE TEMP TABLE IF NOT EXISTS scratch (v text) ON COMMIT DROP; RETURN n; END $$;
             UPDATE machines SET db_role = scratch(db_role);";
        lint(
            &[
                ("migrations/0001_init.sql", GROUPS_INIT, MigrationLint::All),
                ("migrations/0002_groups.sql", BENIGN, MigrationLint::All),
            ],
            true,
            &LintOptions::default(),
        );
        let sql = format!(
            "{BENIGN}
             CREATE FUNCTION enable_rls() RETURNS event_trigger LANGUAGE plpgsql AS $$
             DECLARE r record;
             BEGIN
               FOR r IN SELECT * FROM pg_event_trigger_ddl_commands()
                        WHERE command_tag = 'CREATE TABLE' LOOP
                 EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY', r.object_identity);
               END LOOP;
             END $$;
             CREATE EVENT TRIGGER enable_rls ON ddl_command_end EXECUTE FUNCTION enable_rls();
             CREATE TABLE hits (id int);"
        );
        groups_fail(
            &sql,
            MigrationLint::All,
            "the code this statement runs",
            ANY_STRUCTURE,
        );
    }

    // ── security_definer_without_search_path ───────────────────────────────────────

    #[test]
    fn security_definer_without_search_path_reports_definers_without_a_search_path() {
        let text = "CREATE FUNCTION count_users() RETURNS bigint SECURITY DEFINER
                        LANGUAGE sql AS $$ SELECT count(*) FROM users $$;
                    CREATE FUNCTION pinned() RETURNS bigint SECURITY DEFINER
                        SET search_path = pg_catalog, pg_temp
                        LANGUAGE sql AS $$ SELECT count(*) FROM public.users $$;
                    CREATE FUNCTION invoker() RETURNS bigint
                        LANGUAGE sql AS $$ SELECT count(*) FROM users $$;
                    CREATE FUNCTION atomic() RETURNS bigint SECURITY DEFINER
                        LANGUAGE sql BEGIN ATOMIC SELECT count(*) FROM users; END;
                    CREATE PROCEDURE touch() SECURITY DEFINER
                        LANGUAGE plpgsql AS $$ BEGIN UPDATE users SET email = email; END $$;
                    CREATE FUNCTION altered() RETURNS bigint SECURITY DEFINER
                        LANGUAGE sql AS $$ SELECT count(*) FROM users $$;
                    ALTER FUNCTION altered() SET search_path = pg_catalog, pg_temp;";
        let findings = lint(
            &[
                ("001_base.sql", BASE, MigrationLint::All),
                ("002_functions.sql", text, MigrationLint::All),
            ],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::SecurityDefinerWithoutSearchPath);
        let messages: Vec<&str> = found.iter().map(|f| f.finding.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "SECURITY DEFINER function public.count_users has no SET search_path: it runs \
                 with its owner's privileges but resolves names along the caller's search_path, \
                 where the caller can shadow them",
                "SECURITY DEFINER procedure public.touch has no SET search_path: it runs with \
                 its owner's privileges but resolves names along the caller's search_path, where \
                 the caller can shadow them",
            ],
            "{findings:?}"
        );
        assert!(
            text[found[0].finding.span.clone()].starts_with("CREATE FUNCTION count_users()"),
            "{found:?}"
        );
    }

    #[test]
    fn security_definer_without_search_path_follows_create_or_replace() {
        let findings = lint(
            &[
                (
                    "001_function.sql",
                    "CREATE FUNCTION f() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$;",
                    MigrationLint::All,
                ),
                (
                    "002_definer.sql",
                    "CREATE OR REPLACE FUNCTION f() RETURNS integer SECURITY DEFINER
                         LANGUAGE sql AS $$ SELECT 1 $$;",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::SecurityDefinerWithoutSearchPath);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(found[0].file, 1, "{findings:?}");
    }

    // ── prefer_jsonb ───────────────────────────────────────────────────────

    #[test]
    fn prefer_jsonb_reports_json_columns_by_default() {
        let text =
            "CREATE TABLE docs (id integer PRIMARY KEY, body json, bodies json[], fine jsonb);";
        let findings = lint(
            &[("001_docs.sql", text, MigrationLint::All)],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::PreferJsonb);
        assert_eq!(found.len(), 2, "{findings:?}");
        assert_eq!(found[0].finding.severity, Severity::Warning);
        assert_eq!(
            found[0].finding.message,
            "public.docs.body is json: it has no equality operator, so DISTINCT, GROUP BY, UNION \
             and = fail on it, and every read parses the text again"
        );
        // Off, it reports nothing.
        let mut config = LintConfig::default();
        config
            .levels
            .insert("prefer_jsonb".to_owned(), LintLevel::Off);
        let findings = lint(
            &[("001_docs.sql", text, MigrationLint::All)],
            true,
            &LintOptions::from_config(&config),
        );
        assert!(
            only(&findings, Rule::PreferJsonb).is_empty(),
            "{findings:?}"
        );
    }

    // ── divergences the migration oracle found ─────────────────────────────

    /// A schema with what the oracle's findings needed: a domain with a
    /// constraint and one without, a composite type and its typed table, a
    /// partitioned table with a default partition and an index, a table to
    /// attach, a trigger, a policy and a materialized view.
    const ORACLE_BASE: &str = r#"
        CREATE SCHEMA other;
        CREATE DOMAIN posint AS integer CHECK (VALUE > 0);
        CREATE DOMAIN plain_int AS integer;
        CREATE TYPE pair AS (x integer, y integer);
        CREATE TABLE typed_t OF pair;
        CREATE TABLE t (
            id integer PRIMARY KEY,
            v varchar(10),
            tx text,
            p plain_int,
            chk integer CHECK (chk > 0),
            g integer GENERATED ALWAYS AS (id * 2) STORED,
            gv integer GENERATED ALWAYS AS (id * 2) VIRTUAL
        );
        CREATE INDEX t_v_idx ON t (v);
        CREATE INDEX t_lower_tx_idx ON t (lower(tx));
        CREATE TABLE parted (k integer NOT NULL, v varchar(10)) PARTITION BY RANGE (k);
        CREATE TABLE parted_1 PARTITION OF parted FOR VALUES FROM (0) TO (10);
        CREATE TABLE parted_d PARTITION OF parted DEFAULT;
        CREATE INDEX parted_v_idx ON parted (v);
        CREATE TABLE loose (k integer NOT NULL, v varchar(10));
        CREATE TABLE other.o (id integer PRIMARY KEY);
        CREATE MATERIALIZED VIEW mv AS SELECT id FROM t;
        CREATE UNIQUE INDEX mv_id ON mv (id);
        CREATE TYPE lone AS (x integer);
        CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
        CREATE TRIGGER t_trg BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION trg();
        CREATE POLICY t_pol ON t USING (true);
    "#;

    fn oracle_second(sql: &str) -> Vec<MigrationFinding> {
        lint(
            &[
                ("001_base.sql", ORACLE_BASE, MigrationLint::All),
                ("002_change.sql", sql, MigrationLint::All),
            ],
            true,
            &LintOptions::default(),
        )
    }

    fn messages(findings: &[MigrationFinding], rule: Rule) -> Vec<String> {
        only(findings, rule)
            .into_iter()
            .map(|finding| finding.finding.message)
            .collect()
    }

    #[test]
    fn create_index_blocking_ignores_create_index_on_only() {
        // ON ONLY builds nothing: the partitioned index stays invalid
        // until each partition's is attached.
        let findings = oracle_second("CREATE INDEX ON ONLY parted (k);");
        assert!(
            only(&findings, Rule::CreateIndexBlocking).is_empty(),
            "{findings:?}"
        );
        let findings = oracle_second("CREATE INDEX ON parted (k);");
        assert_eq!(only(&findings, Rule::CreateIndexBlocking).len(), 1);
    }

    #[test]
    fn create_index_blocking_reports_indexes_alter_type_rebuilds() {
        // No rewrite, but a new collation, an expression index, or a
        // partition's index attached to a partitioned one is built again.
        for (sql, message) in [
            (
                "ALTER TABLE t ALTER COLUMN v TYPE varchar(10) COLLATE \"C\";",
                "ALTER COLUMN … TYPE builds index t_v_idx again under an ACCESS EXCLUSIVE \
                 lock, blocking reads and writes on public.t for the whole build",
            ),
            (
                "ALTER TABLE t ALTER COLUMN tx TYPE varchar;",
                "ALTER COLUMN … TYPE builds index t_lower_tx_idx again under an ACCESS \
                 EXCLUSIVE lock, blocking reads and writes on public.t for the whole build",
            ),
            (
                "ALTER TABLE parted ALTER COLUMN v TYPE varchar(20);",
                "ALTER COLUMN … TYPE builds indexes parted_1_v_idx, parted_d_v_idx again \
                 under an ACCESS EXCLUSIVE lock, blocking reads and writes on public.parted \
                 for the whole build",
            ),
        ] {
            let findings = oracle_second(sql);
            assert_eq!(
                messages(&findings, Rule::CreateIndexBlocking),
                [message],
                "{sql}"
            );
        }
        // A plain index survives a binary-coercible change of its column.
        let findings = oracle_second("ALTER TABLE t ALTER COLUMN v TYPE varchar(20);");
        assert!(
            only(&findings, Rule::CreateIndexBlocking).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn create_index_blocking_reports_indexes_attach_partition_builds() {
        let findings = oracle_second(
            "ALTER TABLE parted ATTACH PARTITION loose FOR VALUES FROM (10) TO (20);",
        );
        assert_eq!(
            messages(&findings, Rule::CreateIndexBlocking),
            [
                "ATTACH PARTITION builds index loose_v_idx to match the partitioned table's, \
              under an ACCESS EXCLUSIVE lock, blocking reads and writes on public.loose for \
              the whole build"
            ],
            "{findings:?}"
        );
        // A matching index built beforehand is adopted.
        let findings = lint(
            &[
                ("001_base.sql", ORACLE_BASE, MigrationLint::All),
                (
                    "002_index.sql",
                    "-- no-transaction\nCREATE INDEX CONCURRENTLY loose_v ON loose (v);",
                    MigrationLint::All,
                ),
                (
                    "003_attach.sql",
                    "ALTER TABLE parted ATTACH PARTITION loose FOR VALUES FROM (10) TO (20);",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::CreateIndexBlocking).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn alter_table_rewrite_reports_what_the_oracle_saw_rewrite() {
        for (sql, table) in [
            // A domain with a constraint is checked on every row.
            ("ALTER TABLE t ADD COLUMN x posint;", "public.t"),
            ("ALTER TABLE t ADD COLUMN x posint DEFAULT 1;", "public.t"),
            // A stored generated column's new expression.
            (
                "ALTER TABLE t ALTER COLUMN g SET EXPRESSION AS (id * 3);",
                "public.t",
            ),
            // ALTER TYPE … CASCADE alters the typed tables.
            (
                "ALTER TYPE pair ALTER ATTRIBUTE x TYPE bigint CASCADE;",
                "public.typed_t",
            ),
        ] {
            let findings = oracle_second(sql);
            assert_eq!(
                messages(&findings, Rule::AlterTableRewrite),
                [format!(
                    "ALTER TABLE rewrites every row of {table} under an ACCESS EXCLUSIVE lock"
                )],
                "{sql}"
            );
        }
        for sql in [
            "ALTER TABLE t ADD COLUMN x plain_int;",
            "ALTER TABLE t ALTER COLUMN gv SET EXPRESSION AS (id * 3);",
        ] {
            let findings = oracle_second(sql);
            assert!(
                only(&findings, Rule::AlterTableRewrite).is_empty(),
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn add_constraint_scan_reports_domains_and_rechecked_columns() {
        for sql in [
            "ALTER DOMAIN plain_int ADD CONSTRAINT p_pos CHECK (VALUE > 0);",
            "ALTER DOMAIN plain_int SET NOT NULL;",
            "ALTER DOMAIN plain_int ADD CONSTRAINT p_pos CHECK (VALUE > 0) NOT VALID;
             COMMIT;
             BEGIN;
             ALTER DOMAIN plain_int VALIDATE CONSTRAINT p_pos;",
        ] {
            let findings = oracle_second(sql);
            assert_eq!(
                messages(&findings, Rule::AddConstraintScan),
                [
                    "ALTER DOMAIN public.plain_int validates every row of public.t under a SHARE \
                  lock, blocking writes"
                ],
                "{sql}"
            );
        }
        let findings = oracle_second("ALTER TABLE t ALTER COLUMN chk TYPE integer;");
        assert_eq!(
            messages(&findings, Rule::AddConstraintScan),
            [
                "ALTER COLUMN … TYPE adds the CHECK constraints on chk again, which validates \
              every row of public.t under a lock"
            ],
        );
        // A domain no table uses has nothing to check.
        let findings = oracle_second("ALTER DOMAIN posint ADD CONSTRAINT small CHECK (VALUE < 9);");
        assert!(only(&findings, Rule::AddConstraintScan).is_empty());
    }

    #[test]
    fn set_not_null_scan_reports_a_not_null_constraint() {
        let findings = oracle_second("ALTER TABLE t ADD CONSTRAINT t_v_nn NOT NULL v;");
        assert_eq!(
            messages(&findings, Rule::SetNotNullScan),
            ["adding a NOT NULL constraint scans every row of public.t under a lock"]
        );
        let findings = oracle_second("ALTER TABLE t ADD CONSTRAINT t_v_nn NOT NULL v NOT VALID;");
        assert!(only(&findings, Rule::SetNotNullScan).is_empty());
    }

    #[test]
    fn set_not_null_scan_reports_a_not_null_virtual_column() {
        // PostgreSQL 19 checks a new virtual generated column's NOT NULL
        // over every row (no rewrite); a stored one is computed by the
        // rewrite, and a nullable virtual one needs nothing.
        let findings = oracle_second(
            "ALTER TABLE t ADD COLUMN x integer GENERATED ALWAYS AS (id + 1) VIRTUAL NOT NULL;",
        );
        assert_eq!(
            messages(&findings, Rule::SetNotNullScan),
            ["adding a NOT NULL virtual generated column scans every row of public.t under a lock"]
        );
        for sql in [
            "ALTER TABLE t ADD COLUMN x integer GENERATED ALWAYS AS (id + 1) VIRTUAL;",
            "ALTER TABLE t ADD COLUMN x integer GENERATED ALWAYS AS (id + 1) STORED NOT NULL;",
        ] {
            let findings = oracle_second(sql);
            assert!(only(&findings, Rule::SetNotNullScan).is_empty(), "{sql}");
        }
    }

    #[test]
    fn attach_partition_scan_reports_partition_of_with_a_default_partition() {
        let findings = oracle_second(
            "CREATE TABLE parted_2 PARTITION OF parted FOR VALUES FROM (10) TO (20);",
        );
        assert_eq!(
            messages(&findings, Rule::AttachPartitionScan),
            [
                "CREATE TABLE … PARTITION OF scans every row of the default partition \
              public.parted_d under an ACCESS EXCLUSIVE lock, for rows that belong to parted_2"
            ]
        );
    }

    #[test]
    fn lock_without_timeout_reports_what_the_oracle_saw_lock() {
        for (sql, message) in [
            (
                "CREATE TABLE parted_2 PARTITION OF parted FOR VALUES FROM (10) TO (20);",
                "CREATE TABLE waits for a lock on public.parted",
            ),
            (
                "DROP TRIGGER t_trg ON t;",
                "DROP TRIGGER waits for a lock on public.t",
            ),
            (
                "DROP POLICY t_pol ON t;",
                "DROP POLICY waits for a lock on public.t",
            ),
            (
                "ALTER TRIGGER t_trg ON t RENAME TO renamed;",
                "ALTER TRIGGER waits for a lock on public.t",
            ),
            (
                "ALTER TABLE t RENAME CONSTRAINT t_chk_check TO renamed;",
                "ALTER TABLE waits for a lock on public.t",
            ),
            (
                "ALTER TABLE t SET SCHEMA other;",
                "ALTER TABLE waits for a lock on public.t",
            ),
            (
                "DROP MATERIALIZED VIEW mv;",
                "DROP MATERIALIZED VIEW waits for a lock on public.mv",
            ),
            (
                "ALTER MATERIALIZED VIEW mv RENAME TO renamed;",
                "ALTER MATERIALIZED VIEW waits for a lock on public.mv",
            ),
            (
                "DROP SCHEMA other CASCADE;",
                "DROP SCHEMA waits for a lock on other.o",
            ),
            (
                "DROP DOMAIN plain_int CASCADE;",
                "DROP DOMAIN waits for a lock on public.t",
            ),
            (
                "DROP TYPE pair CASCADE;",
                "DROP TYPE waits for a lock on public.typed_t",
            ),
            (
                "ALTER TYPE pair ADD ATTRIBUTE z integer CASCADE;",
                "ALTER TYPE waits for a lock on public.typed_t",
            ),
        ] {
            let findings = oracle_second(sql);
            let found = messages(&findings, Rule::LockWithoutTimeout);
            assert_eq!(found.len(), 1, "{sql}: {findings:?}");
            assert!(
                found[0].starts_with(message)
                    && found[0].ends_with("it blocks every query on the table"),
                "{sql}: {}",
                found[0]
            );
        }
        let findings = oracle_second("ALTER DOMAIN plain_int SET NOT NULL;");
        assert_eq!(
            messages(&findings, Rule::LockWithoutTimeout),
            [
                "ALTER DOMAIN waits for a lock on public.t with no lock_timeout: queued behind a \
              long transaction, it blocks every write to the table"
            ]
        );
        // Without CASCADE nothing but the type is locked (PostgreSQL refuses
        // to alter a type with typed tables), and a refresh that leaves the
        // readers alone is not reported.
        for sql in [
            "ALTER TYPE lone ADD ATTRIBUTE z integer;",
            "REFRESH MATERIALIZED VIEW CONCURRENTLY mv;",
        ] {
            let findings = oracle_second(sql);
            assert!(
                only(&findings, Rule::LockWithoutTimeout).is_empty(),
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn alter_table_rewrite_inlines_simple_sql_functions() {
        // A VOLATILE SQL function whose body is `SELECT 1` is inlined to a
        // constant before ATExecAddColumn looks: no rewrite. One that calls
        // random(), or a PL/pgSQL one, rewrites.
        let functions = "CREATE FUNCTION one() RETURNS int VOLATILE LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION rnd() RETURNS int VOLATILE LANGUAGE sql
                 AS 'SELECT (random() * 0)::int';
             CREATE FUNCTION pl() RETURNS int VOLATILE LANGUAGE plpgsql AS 'BEGIN RETURN 1; END';";
        for (default, rewrites) in [
            ("one()", false),
            ("coalesce(NULL, one())", false),
            ("rnd()", true),
            ("pl()", true),
        ] {
            let findings = second(&format!(
                "{functions}
                 ALTER TABLE users ADD COLUMN d int DEFAULT {default};"
            ));
            assert_eq!(
                only(&findings, Rule::AlterTableRewrite).len(),
                usize::from(rewrites),
                "{default}: {findings:?}"
            );
        }
    }

    #[test]
    fn migration_rules_skip_tables_without_rows() {
        // A partitioned table with no partition has no rows: nothing to
        // build, validate or rewrite.
        let base = "CREATE TABLE ref (id int PRIMARY KEY);
                    CREATE TABLE empty (a int, b int) PARTITION BY RANGE (a);";
        for sql in [
            "CREATE INDEX ON empty (b);",
            "ALTER TABLE empty ADD PRIMARY KEY (a);",
            "ALTER TABLE empty ADD FOREIGN KEY (b) REFERENCES ref;",
            "ALTER TABLE empty ALTER COLUMN b TYPE bigint;",
        ] {
            let findings = lint(
                &[
                    ("001_base.sql", base, MigrationLint::All),
                    ("002_change.sql", sql, MigrationLint::All),
                ],
                true,
                &LintOptions::default(),
            );
            for rule in [
                Rule::CreateIndexBlocking,
                Rule::AddConstraintScan,
                Rule::AlterTableRewrite,
            ] {
                assert!(only(&findings, rule).is_empty(), "{sql}: {findings:?}");
            }
        }
        // IF NOT EXISTS naming an existing index builds nothing.
        let findings = second("CREATE INDEX IF NOT EXISTS users_email_idx ON users (id);");
        assert!(
            only(&findings, Rule::CreateIndexBlocking).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn create_index_blocking_follows_the_partitions_a_partitioned_index_builds() {
        // The partition already has a matching index: adopted, nothing
        // built. Without it, the partition's is built.
        let base = "CREATE TABLE p (a int, b int) PARTITION BY RANGE (a);
                    CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);";
        for (before, reported) in [("CREATE INDEX p1_b ON p1 (b);", false), ("", true)] {
            let findings = lint(
                &[
                    (
                        "001_base.sql",
                        &format!("{base}{before}"),
                        MigrationLint::All,
                    ),
                    (
                        "002_change.sql",
                        "CREATE INDEX ON p (b);",
                        MigrationLint::All,
                    ),
                ],
                true,
                &LintOptions::default(),
            );
            assert_eq!(
                only(&findings, Rule::CreateIndexBlocking).len(),
                usize::from(reported),
                "{before}: {findings:?}"
            );
        }
    }

    #[test]
    fn scan_rules_report_what_validates_rows() {
        for (base, sql, rule) in [
            // SET NOT NULL validates a NOT VALID NOT NULL constraint.
            (
                "CREATE TABLE t (a int); ALTER TABLE t ADD CONSTRAINT a_nn NOT NULL a NOT VALID;",
                "ALTER TABLE t ALTER COLUMN a SET NOT NULL;",
                Rule::SetNotNullScan,
            ),
            // So does a primary key adopting an index on a nullable column.
            (
                "CREATE TABLE t (a int); CREATE UNIQUE INDEX t_a ON t (a);",
                "ALTER TABLE t ADD CONSTRAINT t_pkey PRIMARY KEY USING INDEX t_a;",
                Rule::SetNotNullScan,
            ),
            // Enforcing a NOT ENFORCED constraint validates it.
            (
                "CREATE TABLE t (a int, CONSTRAINT c CHECK (a > 0) NOT ENFORCED);",
                "ALTER TABLE t ALTER CONSTRAINT c ENFORCED;",
                Rule::AddConstraintScan,
            ),
            // Detaching a referenced partition checks the referencing rows.
            (
                "CREATE TABLE p (id int PRIMARY KEY) PARTITION BY RANGE (id);
                 CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
                 CREATE TABLE r (pid int REFERENCES p);",
                "ALTER TABLE p DETACH PARTITION p1;",
                Rule::AddConstraintScan,
            ),
        ] {
            let findings = lint(
                &[
                    ("001_base.sql", base, MigrationLint::All),
                    ("002_change.sql", sql, MigrationLint::All),
                ],
                true,
                &LintOptions::default(),
            );
            assert_eq!(only(&findings, rule).len(), 1, "{sql}: {findings:?}");
        }
        // A NOT NULL column already validated needs no scan.
        let findings = lint(
            &[
                (
                    "001_base.sql",
                    "CREATE TABLE t (a int NOT NULL); CREATE UNIQUE INDEX t_a ON t (a);",
                    MigrationLint::All,
                ),
                (
                    "002_change.sql",
                    "ALTER TABLE t ADD CONSTRAINT t_pkey PRIMARY KEY USING INDEX t_a;",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::SetNotNullScan).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn table_without_primary_key_reports_tables_any_statement_creates() {
        for sql in [
            "CREATE TABLE src (a int PRIMARY KEY); SELECT a INTO dst FROM src;",
            "CREATE SCHEMA s CREATE TABLE dst (a int);",
        ] {
            let findings = lint(
                &[("001.sql", sql, MigrationLint::All)],
                true,
                &LintOptions::default(),
            );
            assert_eq!(
                only(&findings, Rule::TableWithoutPrimaryKey).len(),
                1,
                "{sql}: {findings:?}"
            );
        }
    }

    #[test]
    fn lock_without_timeout_reports_what_a_drop_cascades_to() {
        let base = "CREATE FUNCTION trf() RETURNS trigger LANGUAGE plpgsql
                        AS 'BEGIN RETURN NEW; END';
                    CREATE TABLE t (a int);
                    CREATE TRIGGER tg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trf();
                    CREATE TYPE ct AS (a int);
                    CREATE TABLE typed OF ct;
                    CREATE FOREIGN DATA WRAPPER w;
                    CREATE SERVER s FOREIGN DATA WRAPPER w;
                    CREATE TABLE pp (a int) PARTITION BY LIST (a);";
        for (sql, message) in [
            (
                "DROP FUNCTION trf() CASCADE;",
                "DROP FUNCTION waits for a lock on public.t",
            ),
            (
                "ALTER INDEX t RENAME TO t2;",
                "ALTER TABLE waits for a lock on public.t",
            ),
            (
                "ALTER TYPE ct RENAME ATTRIBUTE a TO z CASCADE;",
                "ALTER TYPE waits for a lock on public.typed",
            ),
            (
                "CREATE FOREIGN TABLE pf PARTITION OF pp FOR VALUES IN (1) SERVER s;",
                "CREATE FOREIGN TABLE waits for a lock on public.pp",
            ),
        ] {
            let findings = lint(
                &[
                    ("001_base.sql", base, MigrationLint::All),
                    ("002_change.sql", sql, MigrationLint::All),
                ],
                true,
                &LintOptions::default(),
            );
            let found = only(&findings, Rule::LockWithoutTimeout);
            assert_eq!(found.len(), 1, "{sql}: {findings:?}");
            assert!(
                found[0].finding.message.starts_with(message),
                "{sql}: {found:?}"
            );
        }
        // IF EXISTS naming no trigger locks nothing.
        let findings = lint(
            &[
                ("001_base.sql", base, MigrationLint::All),
                (
                    "002_change.sql",
                    "DROP TRIGGER IF EXISTS nosuch ON t;",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        assert!(
            only(&findings, Rule::LockWithoutTimeout).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn a_detach_scan_is_held_against_postgresql_only_when_the_partition_has_rows() {
        // RI_PartitionRemove_Check scans the referencing table only for the
        // detached partition's rows: the migration oracle checks the claim
        // only then, counting rows the migration itself inserted.
        let schema = "CREATE TABLE p (id int PRIMARY KEY, v text NOT NULL) PARTITION BY LIST (id);
                      CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
                      CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2);
                      CREATE TABLE c (id int PRIMARY KEY, pid int NOT NULL REFERENCES p (id));";
        let detach = "ALTER TABLE p DETACH PARTITION p1;";
        for (case, files, checked) in [
            ("3a", vec![schema, detach], false),
            (
                "3b",
                vec![
                    schema,
                    "INSERT INTO p VALUES (1, 'x');\nALTER TABLE p DETACH PARTITION p1;",
                ],
                true,
            ),
            (
                "3c",
                vec![
                    schema,
                    "INSERT INTO p VALUES (2, 'x'); INSERT INTO c VALUES (1, 2);\n\
                     ALTER TABLE p DETACH PARTITION p1;",
                ],
                false,
            ),
            (
                "3d",
                vec![schema, "INSERT INTO p VALUES (1, 'x');", detach],
                true,
            ),
            // A partition the oracle can't read (here, none: IF EXISTS
            // skips the statement) leaves the next statements observed.
            (
                "3e",
                vec![
                    schema,
                    "INSERT INTO p VALUES (1, 'x');\n\
                     ALTER TABLE IF EXISTS nope DETACH PARTITION nope1;\n\
                     ALTER TABLE p DETACH PARTITION p1;",
                ],
                true,
            ),
        ] {
            let files: Vec<(String, &str, MigrationLint)> = files
                .iter()
                .enumerate()
                .map(|(i, sql)| (format!("{:03}.sql", i + 1), *sql, MigrationLint::All))
                .collect();
            let files: Vec<(&str, &str, MigrationLint)> = files
                .iter()
                .map(|(path, sql, lint)| (path.as_str(), *sql, *lint))
                .collect();
            #[cfg(feature = "pg_sanity")]
            crate::rules::oracle::take_stats();
            let findings = lint(&files, true, &LintOptions::default());
            let found = only(&findings, Rule::AddConstraintScan);
            assert_eq!(found.len(), 1, "{case}: {findings:?}");
            assert!(
                found[0]
                    .finding
                    .message
                    .starts_with("DETACH PARTITION checks that no row of public.c"),
                "{case}: {found:?}"
            );
            #[cfg(feature = "pg_sanity")]
            {
                let stats = crate::rules::oracle::take_stats();
                let outcome = |what: &str| {
                    stats
                        .get(&("add_constraint_scan".to_owned(), what.to_owned()))
                        .copied()
                        .unwrap_or(0)
                };
                assert_eq!(
                    (outcome("claim held"), outcome("claim inconclusive")),
                    if checked { (1, 0) } else { (0, 1) },
                    "{case}: {stats:?}"
                );
            }
            #[cfg(not(feature = "pg_sanity"))]
            let _ = checked;
        }
    }

    #[test]
    fn migration_rules_follow_what_postgresql_adopts_or_checks() {
        let run = |base: &str, sql: &str| {
            lint(
                &[
                    ("001_base.sql", base, MigrationLint::All),
                    ("002_change.sql", sql, MigrationLint::All),
                ],
                true,
                &LintOptions::default(),
            )
        };
        // A virtual column's new expression is checked against its CHECK.
        let findings = run(
            "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a) VIRTUAL CHECK (b < 50));",
            "ALTER TABLE t ALTER COLUMN b SET EXPRESSION AS (a * 2);",
        );
        assert_eq!(
            only(&findings, Rule::AddConstraintScan).len(),
            1,
            "{findings:?}"
        );
        // Detaching a partition a partitioned table references checks that
        // table's partitions; a plain table's reference is not checked.
        let base = "CREATE TABLE r (id int PRIMARY KEY) PARTITION BY RANGE (id);
                    CREATE TABLE r2 PARTITION OF r FOR VALUES FROM (0) TO (10);
                    CREATE TABLE a (x int REFERENCES r2 (id));";
        let findings = run(base, "ALTER TABLE r DETACH PARTITION r2;");
        assert!(
            only(&findings, Rule::AddConstraintScan).is_empty(),
            "{findings:?}"
        );
        let findings = run(
            &format!(
                "{base}
                 CREATE TABLE tb (x int) PARTITION BY RANGE (x);
                 CREATE TABLE t3 PARTITION OF tb FOR VALUES FROM (0) TO (100);
                 ALTER TABLE tb ADD FOREIGN KEY (x) REFERENCES r2 (id);"
            ),
            "ALTER TABLE r DETACH PARTITION r2;",
        );
        assert_eq!(
            only(&findings, Rule::AddConstraintScan).len(),
            1,
            "{findings:?}"
        );
        // A partition's equivalent foreign key is adopted, not validated.
        let findings = run(
            "CREATE TABLE ref (a int PRIMARY KEY);
             CREATE TABLE p (a int) PARTITION BY RANGE (a);
             CREATE TABLE pc (a int, CONSTRAINT pc_fk FOREIGN KEY (a) REFERENCES ref);
             ALTER TABLE p ATTACH PARTITION pc FOR VALUES FROM (0) TO (10);",
            "ALTER TABLE p ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES ref;",
        );
        assert!(
            only(&findings, Rule::AddConstraintScan).is_empty(),
            "{findings:?}"
        );
        // ADD COLUMN IF NOT EXISTS of an existing column builds no index.
        let findings = run(
            "CREATE TABLE t (a int);",
            "ALTER TABLE t ADD COLUMN IF NOT EXISTS a int PRIMARY KEY;",
        );
        assert!(
            only(&findings, Rule::CreateIndexBlocking).is_empty(),
            "{findings:?}"
        );
        // DROP SEQUENCE … CASCADE drops the column default using it.
        let findings = run(
            "CREATE SEQUENCE s; CREATE TABLE ts (a int NOT NULL DEFAULT nextval('s'));",
            "DROP SEQUENCE s CASCADE;",
        );
        assert_eq!(
            only(&findings, Rule::LockWithoutTimeout)
                .first()
                .map(|finding| finding.finding.message.as_str()),
            Some(
                "DROP SEQUENCE waits for a lock on public.ts with no lock_timeout: queued \
                 behind a long transaction, it blocks every query on the table"
            ),
            "{findings:?}"
        );
        // A trigger's DEPENDS ON EXTENSION takes no lock blocking writes.
        let findings = run(
            "CREATE EXTENSION hstore;
             CREATE TABLE u (x int);
             CREATE FUNCTION trf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
             CREATE TRIGGER tg BEFORE INSERT ON u FOR EACH ROW EXECUTE FUNCTION trf();",
            "ALTER TRIGGER tg ON u DEPENDS ON EXTENSION hstore;",
        );
        assert!(
            only(&findings, Rule::LockWithoutTimeout).is_empty(),
            "{findings:?}"
        );
    }

    #[test]
    fn lock_without_timeout_sees_an_adopted_self_reference_block_reads() {
        // The partition's own foreign key to t2 is adopted: its triggers on
        // t2 are dropped, under ACCESS EXCLUSIVE.
        let findings = lint(
            &[
                (
                    "001_base.sql",
                    "CREATE TABLE t2 (a int UNIQUE) PARTITION BY RANGE (a);
                     CREATE TABLE t4 PARTITION OF t2 FOR VALUES FROM (MINVALUE) TO (0)
                         PARTITION BY RANGE (a);
                     ALTER TABLE t4 ADD FOREIGN KEY (a) REFERENCES t2 (a) NOT VALID;",
                    MigrationLint::All,
                ),
                (
                    "002_change.sql",
                    "ALTER TABLE t2 ADD FOREIGN KEY (a) REFERENCES t2 (a);",
                    MigrationLint::All,
                ),
            ],
            true,
            &LintOptions::default(),
        );
        let found = only(&findings, Rule::LockWithoutTimeout);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert!(
            found[0]
                .finding
                .message
                .ends_with("it blocks every query on the table"),
            "{found:?}"
        );
    }

    #[test]
    fn column_rules_see_columns_any_statement_creates() {
        for sql in [
            "CREATE SCHEMA s CREATE TABLE b (id int PRIMARY KEY);",
            "CREATE TABLE src (id int); CREATE TABLE b AS SELECT id FROM src;
             ALTER TABLE b ADD PRIMARY KEY (id);",
        ] {
            let findings = lint(
                &[("001.sql", sql, MigrationLint::All)],
                true,
                &opinion_options(&[Rule::PreferBigintPk]),
            );
            assert_eq!(
                only(&findings, Rule::PreferBigintPk).len(),
                1,
                "{sql}: {findings:?}"
            );
        }
    }

    // ── partitioned tables: foreign-key clones and advice PostgreSQL takes ──

    /// Lints `files` with the default options, each as given.
    fn lint_all(files: &[(&str, &str, MigrationLint)]) -> Vec<MigrationFinding> {
        lint(files, true, &LintOptions::default())
    }

    fn in_file(findings: &[MigrationFinding], rule: Rule, file: usize) -> Vec<Finding> {
        only(findings, rule)
            .into_iter()
            .filter(|finding| finding.file == file)
            .map(|finding| finding.finding)
            .collect()
    }

    fn help_of(finding: &Finding) -> &str {
        finding.help.as_deref().unwrap_or_default()
    }

    /// Lints `base` (as `base_lint`), then a help's `recipe`, a file per
    /// statement: a `CONCURRENTLY` one in a file whose first line is
    /// `-- no-transaction`, any other after a `lock_timeout`. The recipe's
    /// files have no finding, and under `pg_sanity` PostgreSQL runs them.
    fn assert_recipe_is_clean(base: &str, base_lint: MigrationLint, recipe: &[&str]) {
        let mut files = vec![("000_base.sql".to_owned(), base.to_owned(), base_lint)];
        for (i, statement) in recipe.iter().enumerate() {
            let sql = if statement.contains("CONCURRENTLY") {
                format!("-- no-transaction\n{statement}")
            } else {
                format!("SET LOCAL lock_timeout = '5s';\n{statement}")
            };
            files.push((format!("{:03}_recipe.sql", i + 1), sql, MigrationLint::All));
        }
        let files: Vec<(&str, &str, MigrationLint)> = files
            .iter()
            .map(|(path, sql, lint)| (path.as_str(), sql.as_str(), *lint))
            .collect();
        let findings = lint_all(&files);
        assert!(
            findings.iter().all(|finding| finding.file == 0),
            "{recipe:?}: {findings:?}"
        );
    }

    const RANGE_USERS_AND_M: &str = "
        CREATE TABLE users (id bigint NOT NULL, PRIMARY KEY (id)) PARTITION BY RANGE (id);
        CREATE TABLE u1 PARTITION OF users FOR VALUES FROM (0) TO (1000);
        CREATE TABLE u2 PARTITION OF users FOR VALUES FROM (1000) TO (2000);
        CREATE TABLE m (id bigint NOT NULL, user_id bigint, PRIMARY KEY (id))
            PARTITION BY RANGE (id);
        CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (1000);
        CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (1000) TO (2000);";

    const LIST_POSTS: &str = "
        CREATE TABLE users (id bigint PRIMARY KEY);
        CREATE TABLE posts (
            id bigint NOT NULL,
            author_id bigint NOT NULL REFERENCES users,
            PRIMARY KEY (id)
        ) PARTITION BY LIST (id);
        CREATE TABLE posts1 PARTITION OF posts FOR VALUES IN (1);
        CREATE TABLE posts2 PARTITION OF posts FOR VALUES IN (2);";

    #[test]
    fn fk_without_index_reports_a_foreign_key_to_a_partitioned_table_once() {
        // A: the clones per referenced partition (m_user_fk_1, _2) and on
        // each partition of m are not reported.
        let findings = lint_all(&[
            ("001_base.sql", RANGE_USERS_AND_M, MigrationLint::All),
            (
                "002_fk.sql",
                "ALTER TABLE m ADD CONSTRAINT m_user_fk FOREIGN KEY (user_id) REFERENCES users (id);",
                MigrationLint::All,
            ),
        ]);
        assert_eq!(
            messages(&findings, Rule::FkWithoutIndex),
            ["foreign key m_user_fk on public.m (user_id) has no index"],
            "{findings:?}"
        );
    }

    #[test]
    fn fk_without_index_reports_a_partitioned_referencing_table_once() {
        // B: one finding, on posts.
        let findings = lint_all(&[("001.sql", LIST_POSTS, MigrationLint::All)]);
        assert_eq!(
            messages(&findings, Rule::FkWithoutIndex),
            ["foreign key posts_author_id_fkey on public.posts (author_id) has no index"],
            "{findings:?}"
        );
        // B2: each leaf partition has an index serving the key.
        // The counter-case: the index on the partitioned table builds one
        // on each partition.
        for indexes in [
            "CREATE INDEX ON posts1 (author_id); CREATE INDEX ON posts2 (author_id);",
            "CREATE INDEX ON posts (author_id);",
        ] {
            let findings = lint_all(&[(
                "001.sql",
                &format!("{LIST_POSTS}{indexes}"),
                MigrationLint::All,
            )]);
            assert!(
                only(&findings, Rule::FkWithoutIndex).is_empty(),
                "{indexes}: {findings:?}"
            );
        }
        // B3: an index ON ONLY the partitioned table serves no partition.
        // So does one partition without its index.
        for indexes in [
            "CREATE INDEX ON ONLY posts (author_id);",
            "CREATE INDEX ON posts1 (author_id);",
        ] {
            let findings = lint_all(&[(
                "001.sql",
                &format!("{LIST_POSTS}{indexes}"),
                MigrationLint::All,
            )]);
            assert_eq!(
                messages(&findings, Rule::FkWithoutIndex),
                ["foreign key posts_author_id_fkey on public.posts (author_id) has no index"],
                "{indexes}: {findings:?}"
            );
        }
    }

    #[test]
    fn fk_without_index_keeps_reporting_a_foreign_key_written_on_a_partition() {
        let findings = lint_all(&[
            ("001_base.sql", RANGE_USERS_AND_M, MigrationLint::All),
            (
                "002_fk.sql",
                "ALTER TABLE m1 ADD CONSTRAINT m1_user_fk FOREIGN KEY (user_id) REFERENCES users (id);",
                MigrationLint::All,
            ),
        ]);
        assert_eq!(
            messages(&findings, Rule::FkWithoutIndex),
            ["foreign key m1_user_fk on public.m1 (user_id) has no index"],
            "{findings:?}"
        );
    }

    #[test]
    fn fk_without_index_reports_a_multi_column_key_to_a_partitioned_table_once() {
        // C2.
        let findings = lint_all(&[(
            "001.sql",
            "CREATE TABLE part_users (tenant int, id bigint, UNIQUE (tenant, id))
                 PARTITION BY LIST (tenant);
             CREATE TABLE part_users1 PARTITION OF part_users FOR VALUES IN (1);
             CREATE TABLE part_users2 PARTITION OF part_users FOR VALUES IN (2);
             CREATE TABLE part_posts (
                 id bigint PRIMARY KEY,
                 tenant int,
                 author_id bigint,
                 FOREIGN KEY (tenant, author_id) REFERENCES part_users (tenant, id)
             );",
            MigrationLint::All,
        )]);
        assert_eq!(
            messages(&findings, Rule::FkWithoutIndex),
            [
                "foreign key part_posts_tenant_author_id_fkey on public.part_posts \
                 (tenant, author_id) has no index"
            ],
            "{findings:?}"
        );
    }

    #[test]
    fn fk_type_mismatch_reports_a_foreign_key_to_a_partitioned_table_once() {
        // C, and the counter-case of a plain referenced table.
        for (users, referenced) in [
            (
                "CREATE TABLE pusers (id int PRIMARY KEY) PARTITION BY LIST (id);
                 CREATE TABLE pusers1 PARTITION OF pusers FOR VALUES IN (1);
                 CREATE TABLE pusers2 PARTITION OF pusers FOR VALUES IN (2);",
                "public.pusers",
            ),
            ("CREATE TABLE pusers (id int PRIMARY KEY);", "public.pusers"),
        ] {
            let findings = lint_all(&[(
                "001.sql",
                &format!(
                    "{users}
                     CREATE TABLE pposts (id bigint PRIMARY KEY, author_id bigint NOT NULL REFERENCES pusers);"
                ),
                MigrationLint::All,
            )]);
            assert_eq!(
                messages(&findings, Rule::FkTypeMismatch),
                [format!(
                    "foreign key pposts_author_id_fkey compares public.pposts.author_id (int8) \
                     with {referenced}.id (int4)"
                )],
                "{findings:?}"
            );
        }
    }

    #[test]
    fn fk_without_index_advises_indexing_a_partitioned_table_through_its_partitions() {
        // B, already applied: the help builds each partition's index
        // concurrently, then the partitioned table's, which adopts them.
        let findings = lint_all(&[("001.sql", LIST_POSTS, MigrationLint::SchemaOnly)]);
        let found = in_file(&findings, Rule::FkWithoutIndex, 0);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            help_of(&found[0]),
            "CREATE INDEX CONCURRENTLY is refused on a partitioned table: first CREATE INDEX \
             CONCURRENTLY an index on (author_id) on each partition (public.posts1, \
             public.posts2), in a migration whose first line is -- no-transaction; then CREATE \
             INDEX ON public.posts (author_id) adopts them instead of building"
        );
        assert_recipe_is_clean(
            LIST_POSTS,
            MigrationLint::SchemaOnly,
            &[
                "CREATE INDEX CONCURRENTLY ON posts1 (author_id);",
                "CREATE INDEX CONCURRENTLY ON posts2 (author_id);",
                "CREATE INDEX ON posts (author_id);",
            ],
        );
        // A plain table keeps the CONCURRENTLY advice.
        let findings = lint_all(&[(
            "001.sql",
            "CREATE TABLE users (id bigint PRIMARY KEY);
             CREATE TABLE posts (id bigint PRIMARY KEY, author_id bigint REFERENCES users);",
            MigrationLint::SchemaOnly,
        )]);
        let found = in_file(&findings, Rule::FkWithoutIndex, 0);
        assert_eq!(
            found.iter().map(help_of).collect::<Vec<_>>(),
            [
                "CREATE INDEX CONCURRENTLY ON public.posts (author_id), in a new migration \
                 whose first line is -- no-transaction"
            ]
        );
    }

    const RANGE_M: &str = "
        CREATE TABLE m (id bigint, v text) PARTITION BY RANGE (id);
        CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (1000);
        CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (1000) TO (2000);";

    const RANGE_M_TWO_LEVELS: &str = "
        CREATE TABLE m (id bigint, v text) PARTITION BY RANGE (id);
        CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (1000);
        CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (1000) TO (2000) PARTITION BY RANGE (id);
        CREATE TABLE m2a PARTITION OF m2 FOR VALUES FROM (1000) TO (1500);
        CREATE TABLE m2b PARTITION OF m2 FOR VALUES FROM (1500) TO (2000);";

    #[test]
    fn create_index_blocking_advises_a_partitioned_table_through_its_partitions() {
        // D1 and D1b: the finding stays, its help builds each leaf
        // partition's index concurrently, never the partitioned tables'.
        for (base, leaves) in [
            (RANGE_M, "public.m1, public.m2"),
            (RANGE_M_TWO_LEVELS, "public.m1, public.m2a, public.m2b"),
        ] {
            let findings = lint_all(&[
                ("001_base.sql", base, MigrationLint::All),
                (
                    "002_index.sql",
                    "CREATE INDEX m_v_idx ON m (v);",
                    MigrationLint::All,
                ),
            ]);
            let found = in_file(&findings, Rule::CreateIndexBlocking, 1);
            assert_eq!(found.len(), 1, "{findings:?}");
            assert_eq!(
                found[0].message,
                "CREATE INDEX without CONCURRENTLY blocks writes on public.m for the whole build"
            );
            assert_eq!(
                help_of(&found[0]),
                format!(
                    "CREATE INDEX CONCURRENTLY is refused on a partitioned table: first CREATE \
                     INDEX CONCURRENTLY the same index on each partition ({leaves}), in a \
                     migration whose first line is -- no-transaction; then this CREATE INDEX on \
                     public.m adopts them instead of building"
                )
            );
            let mut recipe: Vec<String> = leaves
                .split(", ")
                .map(|leaf| format!("CREATE INDEX CONCURRENTLY ON {leaf} (v);"))
                .collect();
            recipe.push("CREATE INDEX m_v_idx ON m (v);".to_owned());
            let recipe: Vec<&str> = recipe.iter().map(String::as_str).collect();
            assert_recipe_is_clean(base, MigrationLint::All, &recipe);
        }
    }

    #[test]
    fn create_index_blocking_advises_attaching_a_partitioned_table_through_its_partitions() {
        // D1b: m, partitioned on two levels, attached to a partitioned
        // table with an index on v.
        let base = format!(
            "{RANGE_M_TWO_LEVELS}
             CREATE TABLE top (id bigint, v text) PARTITION BY RANGE (id);
             CREATE INDEX top_v ON top (v);"
        );
        let attach = "ALTER TABLE top ATTACH PARTITION m FOR VALUES FROM (0) TO (2000);";
        let findings = lint_all(&[
            ("001_base.sql", &base, MigrationLint::All),
            ("002_attach.sql", attach, MigrationLint::All),
        ]);
        let found = in_file(&findings, Rule::CreateIndexBlocking, 1);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            help_of(&found[0]),
            "CREATE INDEX CONCURRENTLY is refused on a partitioned table: first CREATE INDEX \
             CONCURRENTLY each index the partitioned table has on each partition (public.m1, \
             public.m2a, public.m2b), in a migration whose first line is -- no-transaction; \
             ATTACH PARTITION then adopts them instead of building"
        );
        // Attaching then builds no index (the bound is still checked: that
        // is attach_partition_scan's).
        let findings = lint_all(&[
            ("001_base.sql", &base, MigrationLint::All),
            (
                "002_index.sql",
                "-- no-transaction\nCREATE INDEX CONCURRENTLY ON m1 (v);",
                MigrationLint::All,
            ),
            (
                "003_index.sql",
                "-- no-transaction\nCREATE INDEX CONCURRENTLY ON m2a (v);",
                MigrationLint::All,
            ),
            (
                "004_index.sql",
                "-- no-transaction\nCREATE INDEX CONCURRENTLY ON m2b (v);",
                MigrationLint::All,
            ),
            ("005_attach.sql", attach, MigrationLint::All),
        ]);
        assert!(
            only(&findings, Rule::CreateIndexBlocking).is_empty(),
            "{findings:?}"
        );
    }

    /// The recipe for a PRIMARY KEY on `m`'s partitions m1 and m2: NOT
    /// NULL without a scan, a unique index built concurrently and the
    /// constraint using it on each, then the partitioned table's.
    const PRIMARY_KEY_RECIPE: &[&str] = &[
        "ALTER TABLE m1 ADD CONSTRAINT m1_id_nn CHECK (id IS NOT NULL) NOT VALID;",
        "ALTER TABLE m2 ADD CONSTRAINT m2_id_nn CHECK (id IS NOT NULL) NOT VALID;",
        "ALTER TABLE m1 VALIDATE CONSTRAINT m1_id_nn;",
        "ALTER TABLE m2 VALIDATE CONSTRAINT m2_id_nn;",
        "ALTER TABLE m1 ALTER COLUMN id SET NOT NULL;",
        "ALTER TABLE m2 ALTER COLUMN id SET NOT NULL;",
        "ALTER TABLE m1 DROP CONSTRAINT m1_id_nn;",
        "ALTER TABLE m2 DROP CONSTRAINT m2_id_nn;",
        "CREATE UNIQUE INDEX CONCURRENTLY m1_pk ON m1 (id);",
        "CREATE UNIQUE INDEX CONCURRENTLY m2_pk ON m2 (id);",
        "ALTER TABLE m1 ADD CONSTRAINT m1_pkey PRIMARY KEY USING INDEX m1_pk;",
        "ALTER TABLE m2 ADD CONSTRAINT m2_pkey PRIMARY KEY USING INDEX m2_pk;",
        "ALTER TABLE m ADD PRIMARY KEY (id);",
    ];

    #[test]
    fn constraint_index_blocking_advises_a_partitioned_table_through_its_partitions() {
        // D2: the finding stays, its help never says USING INDEX or
        // CONCURRENTLY on m.
        for (sql, kind, not_null) in [
            (
                "ALTER TABLE m ADD CONSTRAINT m_u UNIQUE (id, v);",
                "UNIQUE",
                "",
            ),
            (
                "ALTER TABLE m ADD PRIMARY KEY (id);",
                "PRIMARY KEY",
                "first make the key columns NOT NULL without a scan on each partition \
                 (public.m1, public.m2) (ADD CONSTRAINT … CHECK (column IS NOT NULL) NOT VALID, \
                 VALIDATE CONSTRAINT, SET NOT NULL, then drop the CHECK); ",
            ),
        ] {
            let findings = lint_all(&[
                ("001_base.sql", RANGE_M, MigrationLint::All),
                ("002_constraint.sql", sql, MigrationLint::All),
            ]);
            let found = in_file(&findings, Rule::CreateIndexBlocking, 1);
            assert_eq!(found.len(), 1, "{sql}: {findings:?}");
            assert_eq!(
                help_of(&found[0]),
                format!(
                    "a partitioned table only adopts a partition's index that backs the same \
                     constraint, and refuses ADD CONSTRAINT … USING INDEX: {not_null}CREATE \
                     UNIQUE INDEX CONCURRENTLY on the key on each partition (public.m1, \
                     public.m2), in a migration whose first line is -- no-transaction, and ADD \
                     CONSTRAINT … {kind} USING INDEX with it; then this ALTER TABLE on public.m, \
                     whose key must include the partition key, adopts them instead of building"
                ),
                "{sql}"
            );
        }
        assert_recipe_is_clean(
            RANGE_M,
            MigrationLint::All,
            &[
                "CREATE UNIQUE INDEX CONCURRENTLY m1_u ON m1 (id, v);",
                "CREATE UNIQUE INDEX CONCURRENTLY m2_u ON m2 (id, v);",
                "ALTER TABLE m1 ADD CONSTRAINT m1_u UNIQUE USING INDEX m1_u;",
                "ALTER TABLE m2 ADD CONSTRAINT m2_u UNIQUE USING INDEX m2_u;",
                "ALTER TABLE m ADD CONSTRAINT m_u UNIQUE (id, v);",
            ],
        );
        assert_recipe_is_clean(RANGE_M, MigrationLint::All, PRIMARY_KEY_RECIPE);
    }

    #[test]
    fn table_without_primary_key_advises_a_partitioned_table_through_its_partitions() {
        // D2b, already applied.
        let findings = lint_all(&[("001_base.sql", RANGE_M, MigrationLint::SchemaOnly)]);
        let found = in_file(&findings, Rule::TableWithoutPrimaryKey, 0);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            help_of(&found[0]),
            "in a new migration, a partitioned table only adopts a partition's index that backs \
             the same constraint, and refuses ADD CONSTRAINT … USING INDEX: first make the key \
             columns NOT NULL without a scan on each partition (public.m1, public.m2) (ADD \
             CONSTRAINT … CHECK (column IS NOT NULL) NOT VALID, VALIDATE CONSTRAINT, SET NOT \
             NULL, then drop the CHECK); CREATE UNIQUE INDEX CONCURRENTLY on the key on each \
             partition (public.m1, public.m2), in a migration whose first line is \
             -- no-transaction, and ADD CONSTRAINT … PRIMARY KEY USING INDEX with it; then ALTER \
             TABLE public.m ADD PRIMARY KEY on the key, which must include the partition key \
             (id), adopts them instead of building"
        );
        assert_recipe_is_clean(RANGE_M, MigrationLint::SchemaOnly, PRIMARY_KEY_RECIPE);
    }

    #[test]
    fn create_index_blocking_advises_attaching_to_a_unique_constraint() {
        // D2c: the partitioned table's index backs a UNIQUE constraint, so
        // the attached table needs one backing the same constraint.
        let base = "CREATE TABLE pu (id int, UNIQUE (id)) PARTITION BY RANGE (id);
                    CREATE TABLE pu1 PARTITION OF pu FOR VALUES FROM (0) TO (10);
                    CREATE TABLE loose (id int NOT NULL, CHECK (id >= 10 AND id < 20));";
        let attach = "ALTER TABLE pu ATTACH PARTITION loose FOR VALUES FROM (10) TO (20);";
        let findings = lint_all(&[
            ("001_base.sql", base, MigrationLint::All),
            ("002_attach.sql", attach, MigrationLint::All),
        ]);
        let found = in_file(&findings, Rule::CreateIndexBlocking, 1);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            help_of(&found[0]),
            "a partitioned table only adopts a partition's index that backs the same \
             constraint, and refuses ADD CONSTRAINT … USING INDEX: CREATE UNIQUE INDEX \
             CONCURRENTLY on the key on public.loose, in a migration whose first line is \
             -- no-transaction, and ADD CONSTRAINT … UNIQUE USING INDEX with it; ATTACH \
             PARTITION then adopts them instead of building"
        );
        assert_recipe_is_clean(
            base,
            MigrationLint::All,
            &[
                "CREATE UNIQUE INDEX CONCURRENTLY loose_id ON loose (id);",
                "ALTER TABLE loose ADD CONSTRAINT loose_id UNIQUE USING INDEX loose_id;",
                attach,
            ],
        );
    }

    #[test]
    fn redundant_index_skips_the_clones_of_a_partitioned_index() {
        // D3: only p_a2, not its clone on p1.
        let base = "CREATE TABLE p (a int NOT NULL, b int) PARTITION BY RANGE (a);
                    CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);";
        let indexes = "CREATE INDEX p_a ON p (a); CREATE INDEX p_a2 ON p (a);";
        let findings = lint_all(&[
            ("001_base.sql", base, MigrationLint::All),
            ("002_indexes.sql", indexes, MigrationLint::All),
        ]);
        assert_eq!(
            messages(&findings, Rule::RedundantIndex),
            ["index p_a2 is redundant with p_a"],
            "{findings:?}"
        );
        // Already applied: DROP INDEX, without CONCURRENTLY, locking p and p1.
        let findings = lint_all(&[
            ("001_base.sql", base, MigrationLint::SchemaOnly),
            ("002_indexes.sql", indexes, MigrationLint::SchemaOnly),
        ]);
        let found = only(&findings, Rule::RedundantIndex);
        assert_eq!(found.len(), 1, "{findings:?}");
        assert_eq!(
            help_of(&found[0].finding),
            "DROP INDEX p_a2, in a new migration: DROP INDEX CONCURRENTLY is refused on a \
             partitioned index, and DROP INDEX takes an ACCESS EXCLUSIVE lock on public.p, \
             public.p1 while it runs"
        );
        // Two equal indexes made on the partition itself keep today's
        // finding and help.
        let findings = lint_all(&[
            ("001_base.sql", base, MigrationLint::SchemaOnly),
            (
                "002_indexes.sql",
                "CREATE INDEX p1_b ON p1 (b); CREATE INDEX p1_b2 ON p1 (b);",
                MigrationLint::SchemaOnly,
            ),
        ]);
        let found = only(&findings, Rule::RedundantIndex);
        assert_eq!(
            found
                .iter()
                .map(|finding| (finding.finding.message.as_str(), help_of(&finding.finding)))
                .collect::<Vec<_>>(),
            [(
                "index p1_b2 is redundant with p1_b",
                "DROP INDEX CONCURRENTLY p1_b2, in a new migration whose first line is \
                 -- no-transaction"
            )],
            "{findings:?}"
        );
    }

    /// The messages `rule` reports on the last of `files`, each a migration.
    fn last_file(files: &[&str], rule: Rule) -> Vec<String> {
        let names: Vec<String> = (1..=files.len()).map(|n| format!("{n:03}.sql")).collect();
        let files: Vec<(&str, &str, MigrationLint)> = names
            .iter()
            .zip(files)
            .map(|(name, sql)| (name.as_str(), *sql, MigrationLint::All))
            .collect();
        let findings = lint(&files, true, &LintOptions::default());
        only(&findings, rule)
            .into_iter()
            .filter(|finding| finding.file == files.len() - 1)
            .map(|finding| finding.finding.message)
            .collect()
    }

    const FK_BASE: &str = "
        CREATE TABLE users (id bigint PRIMARY KEY, alt bigint UNIQUE);
        CREATE TABLE m (id bigint NOT NULL, user_id bigint, ref bigint, PRIMARY KEY (id))
            PARTITION BY RANGE (id);
        CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (1000);
        CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (1000) TO (2000);";

    #[test]
    fn add_constraint_scan_sees_partition_foreign_keys_that_differ() {
        let parent =
            "ALTER TABLE m ADD CONSTRAINT m_user_fk FOREIGN KEY (user_id) REFERENCES users (id);";
        let leaves = |m1: &str, m2: &str| {
            format!(
                "ALTER TABLE m1 ADD CONSTRAINT m1_user_fk FOREIGN KEY (user_id) {m1};
                 ALTER TABLE m2 ADD CONSTRAINT m2_user_fk FOREIGN KEY (user_id) {m2};"
            )
        };
        let plain = "REFERENCES users (id)";
        let scan = ["adding a constraint validates every row of public.m under a lock"];
        // A: every way a partition's foreign key differs.
        for option in [
            "DEFERRABLE INITIALLY DEFERRED",
            "ON DELETE CASCADE",
            "ON UPDATE CASCADE",
            "MATCH FULL",
        ] {
            let other = format!("{plain} {option}");
            assert_eq!(
                last_file(
                    &[FK_BASE, &leaves(&other, &other), parent],
                    Rule::AddConstraintScan
                ),
                scan,
                "{option}"
            );
        }
        let other = "REFERENCES users (alt)";
        assert_eq!(
            last_file(
                &[FK_BASE, &leaves(other, other), parent],
                Rule::AddConstraintScan
            ),
            scan
        );
        // A2: one partition differs.
        let deferrable = format!("{plain} DEFERRABLE");
        assert_eq!(
            last_file(
                &[FK_BASE, &leaves(plain, &deferrable), parent],
                Rule::AddConstraintScan
            ),
            scan
        );
        // Identical partition foreign keys are adopted.
        assert_eq!(
            last_file(
                &[FK_BASE, &leaves(plain, plain), parent],
                Rule::AddConstraintScan
            ),
            Vec::<String>::new()
        );
        // Referencing the primary key by default is the same key.
        assert_eq!(
            last_file(
                &[
                    FK_BASE,
                    &leaves("REFERENCES users", "REFERENCES users"),
                    parent
                ],
                Rule::AddConstraintScan
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn self_referencing_partition_foreign_keys_that_differ_are_not_adopted() {
        // A3: the partitions' self-references are deferrable: none is
        // adopted, so the parent's is validated and no partition's
        // triggers on m are dropped.
        let deferred = "REFERENCES m (id) DEFERRABLE INITIALLY DEFERRED";
        let leaves = |m1: &str| {
            format!(
                "ALTER TABLE m1 ADD CONSTRAINT m1_ref_fk FOREIGN KEY (ref) {m1};
                 ALTER TABLE m2 ADD CONSTRAINT m2_ref_fk FOREIGN KEY (ref) {deferred};"
            )
        };
        let parent = "ALTER TABLE m ADD CONSTRAINT m_ref_fk FOREIGN KEY (ref) REFERENCES m (id);";
        let different = [FK_BASE, &leaves(deferred), parent];
        assert_eq!(
            last_file(&different, Rule::AddConstraintScan),
            ["adding a constraint validates every row of public.m under a lock"]
        );
        let lock = last_file(&different, Rule::LockWithoutTimeout);
        assert!(
            lock.iter()
                .all(|message| !message.ends_with("it blocks every query on the table")),
            "{lock:?}"
        );
        // m1's is identical: adopted, its triggers on m dropped.
        let lock = last_file(
            &[FK_BASE, &leaves("REFERENCES m (id)"), parent],
            Rule::LockWithoutTimeout,
        );
        assert!(
            lock.iter()
                .any(|message| message.ends_with("it blocks every query on the table")),
            "{lock:?}"
        );
    }

    #[test]
    fn detach_partition_scan_sees_not_enforced_foreign_keys() {
        let base = "
            CREATE TABLE m (id bigint NOT NULL, v text, PRIMARY KEY (id)) PARTITION BY RANGE (id);
            CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (1000);
            CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (1000) TO (2000);";
        let detach = "ALTER TABLE m DETACH PARTITION m1;";
        let reads = |table: &str| {
            vec![format!(
                "DETACH PARTITION checks that no row of public.{table} references the partition: \
                 it validates every row of public.{table} under a lock"
            )]
        };
        let child = "CREATE TABLE child (id bigint PRIMARY KEY, m_id bigint);";
        // B: a plain table's NOT ENFORCED foreign key to m.
        let fk = format!(
            "{child} ALTER TABLE child ADD CONSTRAINT child_m_fk FOREIGN KEY (m_id) \
             REFERENCES m (id) NOT ENFORCED;"
        );
        assert_eq!(
            last_file(&[base, &fk, detach], Rule::AddConstraintScan),
            reads("child")
        );
        // Its help keeps it NOT ENFORCED: added back NOT VALID, it would
        // start checking new rows of child.
        let all = lint(
            &[
                ("001.sql", base, MigrationLint::All),
                ("002.sql", &fk, MigrationLint::All),
                ("003.sql", detach, MigrationLint::All),
            ],
            true,
            &LintOptions::default(),
        );
        let help = |findings: &[MigrationFinding]| {
            only(findings, Rule::AddConstraintScan)
                .into_iter()
                .filter(|finding| finding.file == 2)
                .map(|finding| finding.finding.help)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            help(&all),
            [Some(
                "the check can't be skipped: detach while public.child is small, or drop the \
                 foreign key first and add it back NOT ENFORCED"
                    .to_owned()
            )]
        );
        // detach_partition_blocking does not change.
        assert_eq!(
            last_file(&[base, &fk, detach], Rule::DetachPartitionBlocking).len(),
            1
        );
        // An enforced one still warns, and is added back NOT VALID.
        let fk = format!(
            "{child} ALTER TABLE child ADD CONSTRAINT child_m_fk FOREIGN KEY (m_id) \
             REFERENCES m (id);"
        );
        assert_eq!(
            last_file(&[base, &fk, detach], Rule::AddConstraintScan),
            reads("child")
        );
        let all = lint(
            &[
                ("001.sql", base, MigrationLint::All),
                ("002.sql", &fk, MigrationLint::All),
                ("003.sql", detach, MigrationLint::All),
            ],
            true,
            &LintOptions::default(),
        );
        assert_eq!(
            help(&all),
            [Some(
                "the check can't be skipped: detach while public.child is small, or drop the \
                 foreign key first and add it back NOT VALID"
                    .to_owned()
            )]
        );
        // A partitioned table's NOT ENFORCED foreign key to m, or to m1.
        let q = "CREATE TABLE q (id bigint, m_id bigint) PARTITION BY RANGE (id);
                 CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (1000);";
        for target in ["m", "m1"] {
            let fk = format!(
                "{q} ALTER TABLE q ADD CONSTRAINT q_m_fk FOREIGN KEY (m_id) \
                 REFERENCES {target} (id) NOT ENFORCED;"
            );
            let found = last_file(&[base, &fk, detach], Rule::AddConstraintScan);
            assert_eq!(found.len(), 1, "{target}: {found:?}");
            assert!(found[0].contains("public.q"), "{target}: {found:?}");
        }
        // The partition m2's NOT ENFORCED foreign key to m (on a column of
        // its own: by the partition key, PostgreSQL's check of m2 is
        // excluded by m2's bound).
        let fk = "ALTER TABLE m ADD COLUMN m_id bigint;
                  ALTER TABLE m2 ADD CONSTRAINT m2_m_fk FOREIGN KEY (m_id) REFERENCES m (id) \
                  NOT ENFORCED;";
        assert_eq!(
            last_file(&[base, fk, detach], Rule::AddConstraintScan),
            reads("m2")
        );
        // A plain table's NOT ENFORCED foreign key to the partition is not
        // read.
        let fk = format!(
            "{child} ALTER TABLE child ADD CONSTRAINT child_m1_fk FOREIGN KEY (m_id) \
             REFERENCES m1 (id) NOT ENFORCED;"
        );
        assert_eq!(
            last_file(&[base, &fk, detach], Rule::AddConstraintScan),
            Vec::<String>::new()
        );
    }

    #[test]
    fn set_not_null_scan_names_the_inheriting_tables_scanned() {
        let pk = "ALTER TABLE p ADD PRIMARY KEY (a);";
        // C: the child's column is scanned.
        let base = "CREATE TABLE p (a int, b text); CREATE TABLE c (x int) INHERITS (p);";
        let found = last_file(&[base, pk], Rule::SetNotNullScan);
        assert_eq!(
            found,
            [
                "ADD PRIMARY KEY sets NOT NULL on the tables inheriting from public.p, which scans \
              every row of public.c under a lock"
            ]
        );
        let all = lint(
            &[
                ("001.sql", base, MigrationLint::All),
                ("002.sql", pk, MigrationLint::All),
            ],
            true,
            &LintOptions::default(),
        );
        let help = only(&all, Rule::SetNotNullScan)[0].finding.help.clone();
        assert_eq!(
            help.as_deref(),
            Some(
                "make the columns NOT NULL on the inheriting tables first: on public.c, add \
                 CHECK (a IS NOT NULL) NOT VALID, VALIDATE it, then SET NOT NULL"
            )
        );
        // C2: ALTER CONSTRAINT … INHERIT.
        let base2 =
            "CREATE TABLE p (a int NOT NULL NO INHERIT); CREATE TABLE c (a int) INHERITS (p);";
        let inherit = "ALTER TABLE p ALTER CONSTRAINT p_a_not_null INHERIT;";
        assert_eq!(
            last_file(&[base2, inherit], Rule::SetNotNullScan),
            [
                "ALTER CONSTRAINT … INHERIT sets NOT NULL on the tables inheriting from public.p, \
              which scans every row of public.c under a lock"
            ]
        );
        // C3: the grandchild too.
        let grandchild = "CREATE TABLE g () INHERITS (c);";
        assert_eq!(
            last_file(&[base, grandchild, pk], Rule::SetNotNullScan),
            [
                "ADD PRIMARY KEY sets NOT NULL on the tables inheriting from public.p, which scans \
              every row of public.c, public.g under a lock"
            ]
        );
        // A child already NOT NULL, or proven by a validated CHECK, is not
        // scanned; nor is a grandchild inheriting its NOT NULL.
        let none = Vec::<String>::new();
        let not_null =
            "CREATE TABLE p (a int, b text); CREATE TABLE c (a int NOT NULL) INHERITS (p);";
        assert_eq!(last_file(&[not_null, pk], Rule::SetNotNullScan), none);
        assert_eq!(
            last_file(&[not_null, grandchild, pk], Rule::SetNotNullScan),
            none
        );
        let check = "ALTER TABLE c ADD CONSTRAINT c_a CHECK (a IS NOT NULL);";
        assert_eq!(last_file(&[base, check, pk], Rule::SetNotNullScan), none);
        for base in [
            "CREATE TABLE p (a int NOT NULL NO INHERIT); CREATE TABLE c (a int NOT NULL) INHERITS (p);",
            &format!("{base2} {check}"),
        ] {
            assert_eq!(
                last_file(&[base, inherit], Rule::SetNotNullScan),
                none,
                "{base}"
            );
        }
    }
}
