//! DDL interpreter: applies DDL statements to a [`PgCatalog`](crate::PgCatalog)
//! in memory.
//!
//! This module parses SQL migration files using `typedpg_pg_query` and mutates the
//! snapshot as if the DDL had been executed against a real PostgreSQL instance.

pub(crate) mod acl;
pub mod aggregates;
pub mod alter;
pub(crate) mod calls;
pub(crate) mod cluster;
pub(crate) mod cmdtag;
pub(crate) mod coldeps;
pub mod collations;
mod comment;
pub(crate) mod const_output;
mod conversion_procs;
pub(crate) mod conversions;
pub(crate) mod cooked;
pub(crate) mod cursors;
pub(crate) mod datetime_output;
pub(crate) mod defaults;
pub(crate) mod depend;
mod dml;
pub(crate) mod do_block;
pub mod drop;
pub(crate) mod event_triggers;
mod expr_kind;
pub mod extensions;
pub(crate) mod fdw;
mod fk_bypass;
pub(crate) mod function_body;
pub mod functions;
pub(crate) mod guc;
pub mod indexes;
pub(crate) mod languages;
pub(crate) mod maintenance;
pub(crate) mod opclass;
pub mod operators;
pub(crate) mod opfamily_members;
pub(crate) mod permissions;
pub(crate) mod policies;
pub(crate) mod prepared;
pub(crate) mod publications;
pub(crate) mod reloptions;
pub(crate) mod roles;
pub(crate) mod rules;
pub mod schema_stmt;
pub(crate) mod seqparams;
pub mod sequences;
pub(crate) mod session;
pub(crate) mod statistics;
pub(crate) mod stored_exprs;
pub(crate) mod symbolic;
pub mod tables;
pub(crate) mod text_search;
pub(crate) mod triggers;
mod txblock;
pub mod types;
pub(crate) mod uncertain;
pub mod util;
pub mod views;
pub(crate) mod volatile;

#[cfg(any(test, feature = "internal", feature = "catalog_export"))]
pub(crate) use views::serialize_subnode;

use typedpg_pg_query::ast;

use crate::pg_catalog::PgCatalog;

// ─── Error type ─────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum DdlError {
    Parse(String),
    /// An error in a migration file, located: what
    /// [`PgCatalog::apply_migration`](crate::PgCatalog::apply_migration)
    /// returns. `source` is the statement's error; `diagnostic` the
    /// rendered location in `filename` — `-->` line, snippet with a caret,
    /// help — that follows its message.
    Migration {
        filename: String,
        source: Box<DdlError>,
        diagnostic: String,
    },
    UnsupportedDdl(String),
    TypeNotFound(String),
    TableNotFound(String),
    DuplicateObject(String),
    ExtensionError(String),
    DependencyError(String),
    /// A NULL where PG requires a value: SQLSTATE 22004
    /// (`null_value_not_allowed`), as `EXECUTE` of a NULL string raises it.
    NullValueNotAllowed(String),
    ViewAnalysis {
        view: String,
        source: Box<crate::error::AnalyzeError>,
    },
    /// An invariant the DDL interpreter relies on was violated — typically a
    /// catalog row that should have been inserted moments before turned out
    /// to be missing, or the OID counter overflowed `u32`. Surfaced as an
    /// error so callers can report the offending DDL without crashing the
    /// macro host process.
    Internal(String),
}

/// The hint appended to a `… does not exist` error for an object the
/// analyzer never saw created: PG's message comes first, verbatim, and the
/// hint follows it. Only a fresh PostgreSQL's objects (the seed) and what
/// the migrations — plus the database's `extra_migrations`, which build the
/// compile-time schema without running — create exist for the analyzer, so
/// an object created outside them (a role the infrastructure creates, a
/// tablespace a DBA made) is declared there.
pub(crate) const EXTERNAL_OBJECT_HINT: &str = " (typedpg knows only a fresh PostgreSQL's objects \
     and what the migrations create; declare an object created outside them in the database's \
     `extra_migrations`)";

/// `role "x" does not exist` plus [`EXTERNAL_OBJECT_HINT`] when `x` is a
/// name a migration could create the role under (not `public` / `none`, not
/// a reserved `pg_` name, no newline).
pub(crate) fn role_not_exist_message(name: &str) -> String {
    let hint = if !name.is_empty()
        && name != "public"
        && name != "none"
        && !name.starts_with("pg_")
        && !name.contains(['\n', '\r'])
    {
        EXTERNAL_OBJECT_HINT
    } else {
        ""
    };
    format!("role \"{name}\" does not exist{hint}")
}

/// `schema "x" does not exist` plus [`EXTERNAL_OBJECT_HINT`] when `x` is a
/// schema a migration could create (not a reserved `pg_` name, not the
/// session's `pg_temp`).
pub(crate) fn schema_not_exist_message(name: &str) -> String {
    let hint = if !name.is_empty() && name != "pg_temp" && !name.starts_with("pg_") {
        EXTERNAL_OBJECT_HINT
    } else {
        ""
    };
    format!("schema \"{name}\" does not exist{hint}")
}

/// `tablespace "x" does not exist` plus [`EXTERNAL_OBJECT_HINT`] when `x`
/// is a name a migration could create the tablespace under (not a reserved
/// `pg_` name).
pub(crate) fn tablespace_not_exist_message(name: &str) -> String {
    let hint = if !name.is_empty() && !name.starts_with("pg_") {
        EXTERNAL_OBJECT_HINT
    } else {
        ""
    };
    format!("tablespace \"{name}\" does not exist{hint}")
}

/// `collation "x" for encoding "UTF8" does not exist` plus
/// [`EXTERNAL_OBJECT_HINT`] unless `x` is qualified into a system schema
/// (`pg_catalog.` / `pg_temp.`), where no migration could create it.
pub(crate) fn collation_not_exist_message(name: &str) -> String {
    let hint = if name.starts_with("pg_catalog.") || name.starts_with("pg_temp.") {
        ""
    } else {
        EXTERNAL_OBJECT_HINT
    };
    format!("collation \"{name}\" for encoding \"UTF8\" does not exist{hint}")
}

impl std::fmt::Display for DdlError {
    /// Display emits the variant's stored message verbatim — variants are for
    /// pattern matching on the kind of failure, not for adding a prefix to
    /// the message. This keeps wording aligned with PG, where the
    /// server-side message contains the full diagnostic; the
    /// `pglite_sanity` cross-check requires our messages to *start with*
    /// PG's message verbatim.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DdlError::Parse(msg)
            | DdlError::UnsupportedDdl(msg)
            | DdlError::TypeNotFound(msg)
            | DdlError::TableNotFound(msg)
            | DdlError::DuplicateObject(msg)
            | DdlError::ExtensionError(msg)
            | DdlError::DependencyError(msg)
            | DdlError::NullValueNotAllowed(msg) => write!(f, "{msg}"),
            DdlError::Internal(msg) => write!(f, "internal DDL interpreter error: {msg}"),
            // The statement's message comes first, verbatim; the
            // diagnostic carries the file name.
            DdlError::Migration { diagnostic, .. } => write!(f, "{}", diagnostic.trim_end()),
            DdlError::ViewAnalysis { view, source } => {
                // Lead with the inner analyzer message so it stays
                // verbatim-aligned with PG's wording (the `pglite_sanity`
                // mirror checks `starts_with` against PG); append the view
                // identifier as supplementary context.
                write!(f, "{source} (while analyzing view '{view}')")
            }
        }
    }
}

impl DdlError {
    /// The SQLSTATE PG raises this error with, for the variants that carry
    /// one.
    pub fn sqlstate(&self) -> Option<&'static str> {
        match self {
            DdlError::NullValueNotAllowed(_) => Some("22004"),
            DdlError::Migration { source, .. } => source.sqlstate(),
            _ => None,
        }
    }
}

impl std::error::Error for DdlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DdlError::Migration { source, .. } => Some(source.as_ref()),
            DdlError::ViewAnalysis { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

// Extension membership is tracked via `pg_depend` rows with deptype=Extension
// (refclassid=PG_EXTENSION_RELID); see `ddl/extensions.rs`.

// ─── Dispatcher ─────────────────────────────────────────────────────────────

/// Apply one migration: its statements, in the transactions the migration
/// runner gives them ([`txblock::Transaction`]).
///
/// On failure, also returns where in `sql` the error is (see
/// [`MigrationFailure`]).
pub(crate) fn apply_migration(db: &mut PgCatalog, sql: &str) -> Result<(), MigrationFailure> {
    struct Noop;
    impl crate::pg_catalog::MigrationObserver for Noop {}
    apply_migration_observed(db, sql, &mut Noop, 0)
}

/// [`apply_migration`], calling `observer` before and after every statement.
/// `span_offset` is added to each statement's span (the byte-order mark
/// `PgCatalog::apply_migration_observed` strips before applying).
pub(crate) fn apply_migration_observed(
    db: &mut PgCatalog,
    sql: &str,
    observer: &mut dyn crate::pg_catalog::MigrationObserver,
    span_offset: usize,
) -> Result<(), MigrationFailure> {
    crate::stack::with_stack(|| apply_migration_here(db, sql, observer, span_offset))
}

fn apply_migration_here(
    db: &mut PgCatalog,
    sql: &str,
    observer: &mut dyn crate::pg_catalog::MigrationObserver,
    span_offset: usize,
) -> Result<(), MigrationFailure> {
    // Errors the analyzer raises while the statements are applied keep their
    // plain messages (that is what `DdlError` reports), but their spans —
    // AST locations, offsets into `sql` — and hints are captured to locate
    // the failure in the file.
    let lex = crate::param::LexOutput::identity(sql);
    let _capture = crate::error::DiagContextGuard::capture(sql, &lex);
    let mut located = None;
    let result = in_migration(db, |db| {
        let parsed = typedpg_pg_query::parse(sql).map_err(|e| {
            let (message, position) = match e {
                typedpg_pg_query::Error::Parse {
                    message, position, ..
                } => (message, position),
                other => (other.to_string(), None),
            };
            located = position.map(|p| crate::error::CapturedDiagnostic {
                pg_message: message.clone(),
                primary: Some(crate::error::DiagnosticLabel::new(
                    crate::error::SourceSpan::syntax_error_at(sql, p, &message),
                    "",
                )),
                secondaries: Vec::new(),
                hint: None,
                notes: Vec::new(),
            });
            // A grammar error carries PG's message verbatim.
            DdlError::Parse(message)
        })?;
        let mut tx = txblock::Transaction::start(db, sql, &parsed.tree.stmts);
        // The statement that opened the explicit block the next one runs
        // in, when the file opened it.
        let mut opened_by = None;
        for raw_stmt in &parsed.tree.stmts {
            let Some(stmt) = raw_stmt.stmt.as_ref() else {
                continue;
            };
            crate::error::take_captured();
            let explicit_before = tx.in_explicit_block();
            if let Err(e) = tx.check(db, stmt).and_then(|()| tx.check_setting(stmt)) {
                located = Some(locate_in_statement(sql, raw_stmt, &e));
                tx.abort(db);
                return Err(e);
            }
            let (start, end) = statement_range(sql, raw_stmt);
            let statement = crate::pg_catalog::MigrationStatement {
                node: stmt,
                span: start + span_offset..end + span_offset,
            };
            observer.before(db, &statement);
            // Once code the analyzer couldn't follow may have changed
            // anything later analysis reads (see `uncertain`), a
            // statement's failure is no longer certain: its effect becomes
            // uncertain too, and the statement fails at its end.
            let structural_before = db.roles.uncertain.unfollowable().is_some();
            // A relation it names without a schema may be a temporary table
            // code the analyzer couldn't follow created earlier in the
            // transaction.
            if !matches!(stmt, ast::Node::TransactionStmt(_))
                && calls::may_name_temporary_table(db, stmt)
            {
                let e = temporary_table_error();
                located = Some(locate_in_statement(sql, raw_stmt, &e));
                tx.abort(db);
                return Err(e);
            }
            let uncertain_start = (db.roles.uncertain.unfollowable().is_some()
                && !matches!(stmt, ast::Node::TransactionStmt(_)))
            .then(|| db.snapshot());
            let result = {
                db.in_transaction_block = tx.in_block();
                with_statement_sql(db, sql, raw_stmt, |db| match stmt {
                    ast::Node::TransactionStmt(t) => tx.control(db, t),
                    _ => apply_statement(db, stmt),
                })
            };
            let result = match (result, uncertain_start) {
                (Err(_), Some(start)) => {
                    // What it would have done, had it run, is uncertain.
                    db.roll_back_to(&start);
                    let mut found = uncertain::Uncertain::default();
                    symbolic::classify_top_level_statement(
                        stmt,
                        symbolic::Runner::of(db),
                        &mut found,
                    );
                    do_block::record(db, &found);
                    Ok(())
                }
                (result, _) => result,
            };
            // What it may have done to anything later analysis reads, out
            // of the analyzer's sight, is an error (see
            // `Uncertain::unfollowable`).
            let result = result.and_then(|()| match db.roles.uncertain.unfollowable() {
                Some(what) if !structural_before && !permissions::in_extension_script() => {
                    Err(structural_error(stmt, &what))
                }
                _ => Ok(()),
            });
            if let Err(e) = result {
                located = Some(locate_in_statement(sql, raw_stmt, &e));
                tx.abort(db);
                return Err(e);
            }
            tx.after(db, stmt);
            observer.after(db, &statement);
            if !tx.in_explicit_block() {
                opened_by = None;
            } else if !explicit_before || matches!(stmt, ast::Node::TransactionStmt(t) if t.chain) {
                opened_by = Some(raw_stmt);
            }
        }
        if let Err(e) = tx.finish(db) {
            located = opened_by.map(|raw_stmt| left_open_location(sql, raw_stmt, &e));
            return Err(e);
        }
        Ok(())
    });
    result.map_err(|error| MigrationFailure {
        error,
        location: located.map(Box::new),
    })
}

thread_local! {
    /// The name of the migration being applied (its file's stem), for the
    /// `migrate accept` advice of [`structural_error`].
    static MIGRATION_NAME: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` applying the migration file `filename`.
pub(crate) fn with_migration_name<R>(filename: &str, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            MIGRATION_NAME.with_borrow_mut(|name| *name = self.0.take());
        }
    }
    let stem = std::path::Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename)
        .to_owned();
    let _restore = Restore(MIGRATION_NAME.with_borrow_mut(|name| name.replace(stem)));
    f()
}

/// The first words of [`structural_error`]'s message.
pub(crate) const STRUCTURAL_ERROR: &str = "typedpg can't follow what ";

/// The error of a migration statement naming, without a schema, a
/// relation that may be a temporary table code earlier in its transaction
/// created out of the analyzer's sight.
fn temporary_table_error() -> DdlError {
    let name = MIGRATION_NAME
        .with_borrow(Clone::clone)
        .unwrap_or_else(|| "<migration>".to_owned());
    DdlError::UnsupportedDdl(format!(
        "{STRUCTURAL_ERROR}this statement refers to: code earlier in its transaction may have \
         created a temporary table typedpg can't follow, which a relation named without a \
         schema may be. Name the relation with its schema, or rewrite the code creating the \
         temporary table as plain statements typedpg can follow; if this migration has already \
         run, rewrite it equivalently and record it without running it: `cargo typedpg migrate \
         accept {name}` (`npx typedpg migrate accept {name}`)"
    ))
}

/// The error of migration statement `stmt`, which runs code the analyzer
/// couldn't follow that may change what later analysis reads (`what`, see
/// [`uncertain::Uncertain::unfollowable`]): the analyzer models what the
/// catalog certainly is, and the code may have made anything it reads
/// different.
fn structural_error(stmt: &ast::Node, what: &str) -> DdlError {
    let code = match stmt {
        ast::Node::DoStmt(_) => "this DO block",
        ast::Node::CallStmt(_) => "the procedure this CALL runs",
        _ => "the code this statement runs",
    };
    let name = MIGRATION_NAME
        .with_borrow(Clone::clone)
        .unwrap_or_else(|| "<migration>".to_owned());
    DdlError::UnsupportedDdl(format!(
        "{STRUCTURAL_ERROR}{code} does to the schema: {what}. Rewrite it as plain statements \
         typedpg can follow; if this migration has already run, rewrite it equivalently and \
         record it without running it: `cargo typedpg migrate accept {name}` (`npx typedpg \
         migrate accept {name}`)"
    ))
}

/// A migration that failed: the error, and — when known — where in the
/// migration's SQL it is, as a diagnostic whose spans are byte offsets
/// into it.
pub(crate) struct MigrationFailure {
    pub error: DdlError,
    pub location: Option<Box<crate::error::CapturedDiagnostic>>,
}

/// Where a migration that ends inside a transaction block it opened is
/// wrong: the `BEGIN` (`raw_stmt`) that opened it, with how to fix it.
fn left_open_location(
    sql: &str,
    raw_stmt: &typedpg_pg_query::ast::RawStmt,
    error: &DdlError,
) -> crate::error::CapturedDiagnostic {
    let (start, _) = statement_range(sql, raw_stmt);
    let first = first_token_offset(sql, start);
    let span = crate::error::SourceSpan::at_token(sql, first)
        .unwrap_or_else(|| crate::error::SourceSpan::one_char_at(first));
    crate::error::CapturedDiagnostic {
        pg_message: error.to_string(),
        primary: Some(crate::error::DiagnosticLabel::new(
            span,
            "this transaction block is never committed",
        )),
        secondaries: Vec::new(),
        hint: Some(typedpg_core::migrations::machine::LEFT_TRANSACTION_OPEN_HINT.to_string()),
        notes: Vec::new(),
    }
}

/// Where `error`, raised by the statement `raw_stmt` of `sql`, is: the
/// diagnostic the analyzer captured for it when that is this error's and
/// points into the statement — the offending token, with its label and
/// hint — else the statement's first token.
fn locate_in_statement(
    sql: &str,
    raw_stmt: &typedpg_pg_query::ast::RawStmt,
    error: &DdlError,
) -> crate::error::CapturedDiagnostic {
    let (start, end) = statement_range(sql, raw_stmt);
    let message = error.to_string();
    let captured = crate::error::take_captured().filter(|c| message.starts_with(&c.pg_message));
    let in_statement = |label: &crate::error::DiagnosticLabel| {
        label.span.start >= start && label.span.start < end.max(start + 1)
    };
    match captured {
        Some(mut c) if c.primary.as_ref().is_some_and(in_statement) => {
            c.secondaries.retain(in_statement);
            c
        }
        captured => {
            // The error has no usable position: point at the name it is
            // about when the statement spells it once, else at the
            // statement.
            let (span, label) = match named_token(sql, start, end, &message) {
                Some(span) => (span, ""),
                None => {
                    let first = first_token_offset(sql, start);
                    let span = crate::error::SourceSpan::at_token(sql, first)
                        .unwrap_or_else(|| crate::error::SourceSpan::one_char_at(first));
                    (span, "in this statement")
                }
            };
            let (hint, notes) = captured.map(|c| (c.hint, c.notes)).unwrap_or_default();
            crate::error::CapturedDiagnostic {
                pg_message: message,
                primary: Some(crate::error::DiagnosticLabel::new(span, label)),
                secondaries: Vec::new(),
                hint,
                notes,
            }
        }
    }
}

/// The one token of `sql[start..end]` naming what `message` is about: the
/// name PG quotes in a `… "name" does not exist` / `… already exists` /
/// `… is not …` message (its last dotted part), when exactly one
/// identifier of the statement spells it — case-folded unless quoted, as
/// PG reads identifiers. `None` when the statement has none or several.
fn named_token(
    sql: &str,
    start: usize,
    end: usize,
    message: &str,
) -> Option<crate::error::SourceSpan> {
    let first_line = message.lines().next()?;
    let (_, rest) = first_line.split_once('"')?;
    let (quoted, after) = rest.split_once('"')?;
    if !(after.starts_with(" does not exist")
        || after.starts_with(" already exists")
        || after.starts_with(" is not "))
    {
        return None;
    }
    let name = quoted.rsplit('.').next()?;
    if name.is_empty() {
        return None;
    }
    let text = sql.get(start..end)?;
    let scanned = typedpg_pg_query::scan(text).ok()?;
    let mut found = scanned.tokens.iter().filter_map(|t| {
        let (s, e) = (usize::try_from(t.start).ok()?, usize::try_from(t.end).ok()?);
        let token = text.get(s..e)?;
        let spelled = match token.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
            Some(inner) => inner.replace("\"\"", "\""),
            None => token.to_lowercase(),
        };
        (spelled == name).then(|| crate::error::SourceSpan::new(start + s, start + e))
    });
    let span = found.next()?;
    found.next().is_none().then_some(span)
}

/// The byte range of `raw_stmt` in `sql` (`stmt_len` 0 means "to the end").
fn statement_range(sql: &str, raw_stmt: &typedpg_pg_query::ast::RawStmt) -> (usize, usize) {
    let start = usize::try_from(raw_stmt.stmt_location)
        .unwrap_or(0)
        .min(sql.len());
    let end = match usize::try_from(raw_stmt.stmt_len) {
        Ok(0) | Err(_) => sql.len(),
        Ok(len) => (start + len).min(sql.len()),
    };
    (start, end)
}

/// The offset of the first token at or after `at`: a statement's location
/// is where the previous one ended, before the whitespace and comments
/// that lead into it.
fn first_token_offset(sql: &str, mut at: usize) -> usize {
    let bytes = sql.as_bytes();
    loop {
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if bytes[at..].starts_with(b"--") {
            // scan.l's `non_newline` is `[^\n\r]`: a lone CR ends the
            // comment too.
            at = sql[at..]
                .find(['\n', '\r'])
                .map_or(sql.len(), |n| at + n + 1);
        } else if bytes[at..].starts_with(b"/*") {
            // Block comments nest.
            let mut depth = 0usize;
            while at < bytes.len() {
                if bytes[at..].starts_with(b"/*") {
                    depth += 1;
                    at += 2;
                } else if bytes[at..].starts_with(b"*/") {
                    depth -= 1;
                    at += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    at += 1;
                }
            }
        } else {
            return at;
        }
    }
}

/// Parse and apply all DDL statements in a SQL string that runs inside
/// another statement (an extension's scripts).
pub(crate) fn apply_sql_to(db: &mut PgCatalog, sql: &str) -> Result<(), DdlError> {
    // The statements' locations are offsets into `sql`, not the migration.
    let _barrier = crate::error::DiagContextGuard::barrier();
    in_migration(db, |db| {
        let parsed = parse(sql)?;
        for raw_stmt in &parsed.tree.stmts {
            let Some(stmt) = raw_stmt.stmt.as_ref() else {
                continue;
            };
            with_statement_sql(db, sql, raw_stmt, |db| apply_statement(db, stmt))?;
        }
        Ok(())
    })
}

/// Run `f` in the migrations' session.
fn in_migration(
    db: &mut PgCatalog,
    f: impl FnOnce(&mut PgCatalog) -> Result<(), DdlError>,
) -> Result<(), DdlError> {
    let was_in_migration = std::mem::replace(&mut db.in_migration, true);
    // `$user` resolves only in the migrations' session.
    db.refresh_search_path();
    let result = f(db);
    db.in_migration = was_in_migration;
    db.refresh_search_path();
    result
}

fn parse(sql: &str) -> Result<typedpg_pg_query::ParseResult, DdlError> {
    // A grammar error carries PG's message verbatim.
    typedpg_pg_query::parse(sql).map_err(|e| {
        DdlError::Parse(match e {
            typedpg_pg_query::Error::Parse { message, .. } => message,
            other => other.to_string(),
        })
    })
}

/// Run `f` with [`PgCatalog::statement_sql`] set to the text of `raw_stmt`.
fn with_statement_sql(
    db: &mut PgCatalog,
    sql: &str,
    raw_stmt: &typedpg_pg_query::ast::RawStmt,
    f: impl FnOnce(&mut PgCatalog) -> Result<(), DdlError>,
) -> Result<(), DdlError> {
    let (start, end) = statement_range(sql, raw_stmt);
    let text = sql.get(start..end).map(str::to_owned);
    // Statements may apply nested SQL (extension scripts): restore the
    // outer statement's text afterwards.
    let outer = std::mem::replace(&mut db.statement_sql, text);
    // A DDL statement's expressions are resolved (and validated), not read
    // for what calls in them make: that is for the queries. (Reading every
    // JSON-schema CHECK's nested functions while a schema dump is applied
    // made it several times slower.)
    let result = crate::expr::inline::resolving_only(|| f(db));
    db.statement_sql = outer;
    db.forget_inline_body_trust();
    result
}

/// The statement being applied defines or runs user code, which may open
/// or close cursors ([`cursors::Cursors::note_user_code`]).
pub(super) fn note_user_code(db: &mut PgCatalog) {
    if let Some(text) = db.statement_sql.as_deref() {
        let text = text.to_owned();
        db.cursors.note_user_code(&text);
    }
}

/// Apply a single parsed statement, noting what it does to foreign-key
/// checks (`fk_bypass`).
fn apply_statement(db: &mut PgCatalog, stmt: &ast::Node) -> Result<(), DdlError> {
    // A statement a `DO` block or a routine's body runs is not top-level:
    // what PreventInTransactionBlock refuses fails first (a migration's
    // own statements are checked by its transaction, `txblock`).
    if do_block::running_body() {
        txblock::check_in_body(db, stmt)?;
    }
    // Under a role the privilege checks apply to, the search path holds
    // only the schemas it may use, which the previous statement may have
    // changed.
    if permissions::restricted_role(db).is_some() {
        db.refresh_search_path();
    }
    permissions::check_statement(db, stmt)?;
    fk_bypass::note(db, stmt);
    // The migration's session reads datetime literals under its DateOrder
    // and IntervalStyle.
    let order = db.datestyle.get().1;
    let sql_standard = db.intervalstyle.get() == session::IntervalStyle::SqlStandard;
    let dispatched = crate::datetime_input::with_input_settings(order, sql_standard, || {
        dispatch_statement(db, stmt)
    });
    if let Err(e) = dispatched {
        stored_exprs::discard_pending_reg_constants();
        return Err(e);
    }
    // What the user code it ran without the analyzer following it may have
    // changed: the routines it called, the triggers it fired (a `SELECT`
    // and a `CALL` record theirs, but for the calls they ran).
    if !matches!(stmt, ast::Node::SelectStmt(s) if s.into_clause.is_none())
        && !matches!(stmt, ast::Node::CallStmt(_))
    {
        calls::record_statement(db, stmt, &[]);
    }
    // A rename or a move writes no stored expression of its own: what it
    // rewrote (a policy's, a CHECK's names) is still bound.
    if matches!(
        stmt,
        ast::Node::RenameStmt(_) | ast::Node::AlterObjectSchemaStmt(_)
    ) || matches!(stmt, ast::Node::AlterEnumStmt(e) if !e.old_val.is_empty())
    {
        stored_exprs::note_all_bound(db);
    }
    // A column or domain that changes type changes what a literal cast to
    // it coerces to: the expressions whose `regrole` / `regdatabase`
    // constants were refused or found harmless are checked again.
    if changes_column_types(stmt) {
        db.refused_stored_exprs.clear();
    }
    // The stored expressions it wrote are bound to the objects their names
    // find under the search path it ran with.
    stored_exprs::bind_stored_expressions(db)
}

/// Whether `stmt` changes the type of a column (or of a domain, whose
/// `ALTER DOMAIN … SET DATA TYPE` arrives as one).
fn changes_column_types(stmt: &ast::Node) -> bool {
    let ast::Node::AlterTableStmt(alter) = stmt else {
        return false;
    };
    alter.cmds.iter().any(|command| {
        matches!(command.as_ref(), Some(ast::Node::AlterTableCmd(command))
            if command.subtype == ast::AlterTableType::AtAlterColumnType)
    })
}

/// Apply a single parsed statement, by kind.
fn dispatch_statement(db: &mut PgCatalog, stmt: &ast::Node) -> Result<(), DdlError> {
    match stmt {
        // ── Tables ──────────────────────────────────────────────────
        ast::Node::CreateStmt(s) => tables::create_plain_table(db, s),
        ast::Node::AlterTableStmt(s) => tables::alter_table(db, s),
        ast::Node::CreateForeignTableStmt(s) => tables::create_foreign_table(db, s),
        ast::Node::RefreshMatViewStmt(s) => views::refresh_materialized_view(db, s),

        // ── Types ───────────────────────────────────────────────────
        ast::Node::CreateDomainStmt(s) => types::create_domain(db, s),
        ast::Node::CreateEnumStmt(s) => types::create_enum(db, s),
        ast::Node::CompositeTypeStmt(s) => types::create_composite(db, s),
        ast::Node::CreateRangeStmt(s) => types::create_range(db, s),
        ast::Node::AlterEnumStmt(s) => types::alter_enum(db, s),
        ast::Node::AlterDomainStmt(s) => types::alter_domain(db, s),

        // ── Drop ────────────────────────────────────────────────────
        ast::Node::DropStmt(s) => drop::drop_objects(db, s),

        // ── Schema ──────────────────────────────────────────────────
        ast::Node::CreateSchemaStmt(s) => schema_stmt::create_schema(db, s),

        // ── Sequences ───────────────────────────────────────────────
        ast::Node::CreateSeqStmt(s) => sequences::create_sequence(db, s),
        ast::Node::AlterSeqStmt(s) => sequences::alter_sequence(db, s),

        // ── Functions ───────────────────────────────────────────────
        ast::Node::CreateFunctionStmt(s) => {
            functions::create_function(db, s)?;
            // A SQL-standard body is stored analyzed.
            stored_exprs::refuse_unstorable_constant_casts(db, [s.sql_body.as_ref()])?;
            note_user_code(db);
            Ok(())
        }
        ast::Node::AlterFunctionStmt(s) => functions::alter_function(db, s),

        // ── Views ───────────────────────────────────────────────────
        ast::Node::ViewStmt(s) => views::create_view(db, s)
            .and_then(|()| stored_exprs::refuse_unstorable_constant_casts(db, [s.query.as_ref()])),
        ast::Node::CreateTableAsStmt(s) => {
            views::create_table_as(db, s)?;
            // A materialized view keeps its query.
            if s.objtype == ast::ObjectType::ObjectMatview {
                stored_exprs::refuse_unstorable_constant_casts(db, [s.query.as_ref()])?;
            }
            Ok(())
        }

        // ── Extensions ──────────────────────────────────────────────
        ast::Node::CreateExtensionStmt(s) => extensions::create_extension(db, s),
        ast::Node::AlterExtensionStmt(s) => extensions::alter_extension(db, s),

        // ── Type definitions (CREATE TYPE name (...)) and casts ─────
        ast::Node::DefineStmt(s) => {
            use typedpg_pg_query::ast::ObjectType;
            match s.kind {
                ObjectType::ObjectType => types::define_type(db, s),
                ObjectType::ObjectOperator => operators::define_operator(db, s),
                ObjectType::ObjectAggregate => aggregates::define_aggregate(db, s),
                ObjectType::ObjectCollation => collations::define_collation(db, s),
                ObjectType::ObjectTsconfiguration
                | ObjectType::ObjectTsdictionary
                | ObjectType::ObjectTsparser
                | ObjectType::ObjectTstemplate => text_search::define(db, s),
                // Other DefineStmt kinds (text search, etc.) are irrelevant
                // for static type analysis.
                _ => Ok(()),
            }
        }
        ast::Node::CreateCastStmt(s) => types::create_cast(db, s),

        // ── ALTER ... RENAME / SET SCHEMA ───────────────────────────
        ast::Node::RenameStmt(s) => alter::rename(db, s),
        ast::Node::AlterObjectSchemaStmt(s) => alter::set_schema(db, s),

        // ── Session state (search_path) ─────────────────────────────
        ast::Node::VariableSetStmt(s) => session::variable_set(db, s),
        ast::Node::AlterDatabaseSetStmt(s) => session::alter_database_set(db, s),
        // Top-level transaction control goes through the migration's
        // `txblock::Transaction`; this is what one nested in another
        // statement's SQL does.
        ast::Node::TransactionStmt(s) => session::transaction(db, s),
        ast::Node::SelectStmt(s) if s.into_clause.is_some() => views::select_into(db, s),
        // A migration's query runs: what the planner folds is checked.
        ast::Node::SelectStmt(s) => {
            dml::check_executed(db, stmt)?;
            session::select_side_effects(db, stmt, s)
        }
        ast::Node::InsertStmt(_)
        | ast::Node::UpdateStmt(_)
        | ast::Node::DeleteStmt(_)
        | ast::Node::MergeStmt(_) => dml::check_executed(db, stmt),
        // Checked, then the procedure's body runs (ExecuteCallStmt).
        ast::Node::CallStmt(_) => do_block::call(db, stmt),

        // ── Indexes ─────────────────────────────────────────────────
        // Indexes don't change query result types, but expression indexes
        // forbid VOLATILE functions (CREATE INDEX walks the expression
        // tree to detect them).
        ast::Node::IndexStmt(s) => indexes::create_index(db, s),

        // ── No-ops (irrelevant for type analysis) ───────────────────
        ast::Node::CommentStmt(s) => comment::comment_on(db, s),
        ast::Node::AlterOwnerStmt(s) => comment::alter_owner(db, s),
        ast::Node::CreateTrigStmt(s) => {
            triggers::create_trigger(db, s).and_then(|()| coldeps::record_trigger(db, s))
        }
        ast::Node::GrantStmt(s) => acl::grant(db, s),
        ast::Node::AlterRoleSetStmt(s) => roles::alter_role_set(db, s),
        ast::Node::GrantRoleStmt(s) => roles::grant_role(db, s),
        ast::Node::CreateRoleStmt(s) => roles::create_role(db, s),
        ast::Node::AlterRoleStmt(s) => roles::alter_role(db, s),
        ast::Node::DropRoleStmt(s) => roles::drop_role(db, s),
        ast::Node::ReassignOwnedStmt(s) => roles::reassign_owned(db, s),
        ast::Node::DropOwnedStmt(s) => roles::drop_owned(db, s),
        ast::Node::CreatePolicyStmt(s) => {
            policies::create_policy(db, s).and_then(|()| coldeps::record_policy(db, s))
        }
        ast::Node::AlterPolicyStmt(s) => {
            policies::alter_policy(db, s).and_then(|()| coldeps::record_policy_alter(db, s))
        }
        ast::Node::RuleStmt(s) => rules::create_rule(db, s)
            .and_then(|(qual, actions)| coldeps::record_rule(db, s, &qual, &actions))
            .and_then(|()| {
                stored_exprs::refuse_unstorable_constant_casts(
                    db,
                    std::iter::once(s.where_clause.as_ref()).chain(s.actions.iter().map(Option::as_ref)),
                )
            }),
        ast::Node::CreateAmStmt(s) => opclass::create_am(db, s),
        ast::Node::CreateConversionStmt(s) => conversions::create_conversion(db, s),
        ast::Node::CreatePLangStmt(s) => languages::create_language(db, s),
        ast::Node::CreateTransformStmt(s) => languages::create_transform(db, s),
        ast::Node::AlterTsConfigurationStmt(s) => text_search::alter_configuration(db, s),
        ast::Node::AlterTsDictionaryStmt(s) => text_search::alter_dictionary(db, s),
        ast::Node::CreateEventTrigStmt(s) => event_triggers::create_event_trigger(db, s),
        ast::Node::AlterEventTrigStmt(s) => event_triggers::alter_event_trigger(db, s),
        ast::Node::CreatePublicationStmt(s) => publications::create_publication(db, s),
        ast::Node::AlterPublicationStmt(s) => publications::alter_publication(db, s),
        // Compiled first (plpgsql_compile_inline), then run.
        ast::Node::DoStmt(s) => {
            function_body::do_block(db, s)?;
            note_user_code(db);
            do_block::execute(db, s)
        }
        ast::Node::AlterExtensionContentsStmt(s) => extensions::alter_extension_contents(db, s),
        ast::Node::CreateFdwStmt(s) => fdw::create_fdw(db, s),
        ast::Node::AlterFdwStmt(s) => fdw::alter_fdw(db, s),
        ast::Node::CreateForeignServerStmt(s) => fdw::create_server(db, s),
        ast::Node::AlterForeignServerStmt(s) => fdw::alter_server(db, s),
        ast::Node::CreateUserMappingStmt(s) => fdw::create_user_mapping(db, s),
        ast::Node::AlterUserMappingStmt(s) => fdw::alter_user_mapping(db, s),
        ast::Node::DropUserMappingStmt(s) => fdw::drop_user_mapping(db, s),
        ast::Node::ImportForeignSchemaStmt(s) => fdw::import_foreign_schema(db, s),
        ast::Node::CreateStatsStmt(s) => statistics::create_statistics(db, s),
        ast::Node::AlterStatsStmt(s) => statistics::alter_statistics(db, s),
        ast::Node::CreateOpClassStmt(s) => opclass::create_opclass(db, s),
        ast::Node::CreateOpFamilyStmt(s) => opclass::create_opfamily(db, s),
        ast::Node::AlterOpFamilyStmt(s) => opclass::alter_opfamily(db, s),
        ast::Node::TruncateStmt(s) => maintenance::truncate(db, s),
        ast::Node::CopyStmt(s) => maintenance::copy(db, s),
        ast::Node::RepackStmt(s) => maintenance::repack(db, s),
        ast::Node::ReindexStmt(s) => maintenance::reindex(db, s),
        ast::Node::VacuumStmt(s) => maintenance::vacuum(db, s),
        ast::Node::LockStmt(s) => maintenance::lock(db, s),
        ast::Node::SecLabelStmt(s) => maintenance::security_label(s),
        ast::Node::AlterDefaultPrivilegesStmt(s) => acl::alter_default_privileges(db, s),
        ast::Node::ConstraintsSetStmt(s) => session::set_constraints(db, s),
        ast::Node::ExplainStmt(s) => session::explain(db, s),
        ast::Node::CreateTableSpaceStmt(s) => cluster::create_tablespace(db, s),
        ast::Node::DropTableSpaceStmt(s) => cluster::drop_tablespace(db, s),
        ast::Node::AlterTableSpaceOptionsStmt(s) => cluster::alter_tablespace_options(db, s),
        ast::Node::CreateSubscriptionStmt(s) => cluster::create_subscription(db, s),
        ast::Node::AlterSubscriptionStmt(s) => cluster::alter_subscription(db, s),
        ast::Node::DropSubscriptionStmt(s) => cluster::drop_subscription(db, s),
        ast::Node::AlterOperatorStmt(s) => operators::alter_operator(db, s),
        ast::Node::VariableShowStmt(_)
        | ast::Node::NotifyStmt(_)
        | ast::Node::ListenStmt(_)
        | ast::Node::UnlistenStmt(_)
        // Statements PG accepts in a migration that don't change anything the
        // static analysis reads: DML and procedure calls (like the SELECT /
        // INSERT above), statistics, database / system settings,
        // ownership, publications and subscriptions, event triggers,
        // operator families, text search configuration, foreign-data
        // wrappers / servers / user mappings,
        // tablespaces, conversions, languages, transforms, security labels,
        // and type property changes (`ALTER TYPE t SET (...)`).
        | ast::Node::LoadStmt(_)
        | ast::Node::AlterDatabaseStmt(_)
        | ast::Node::AlterDatabaseRefreshCollStmt(_)
        | ast::Node::AlterSystemStmt(_) => Ok(()),
        ast::Node::CheckPointStmt(s) => maintenance::checkpoint(db, s),
        ast::Node::WaitStmt(s) => maintenance::wait_for_lsn(s),
        ast::Node::AlterObjectDependsStmt(s) => extensions::alter_object_depends(db, s),
        // `ALTER COLLATION name REFRESH VERSION`: only the name matters.
        ast::Node::AlterCollationStmt(s) => collations::refresh_version(db, s),
        ast::Node::AlterTypeStmt(s) => types::alter_type(db, s),
        ast::Node::AlterTableMoveAllStmt(s) => tables::alter_table_move_all(db, s),
        ast::Node::PrepareStmt(s) => prepared::prepare(db, s),
        ast::Node::ExecuteStmt(s) => prepared::execute(db, s),
        ast::Node::DeallocateStmt(s) => prepared::deallocate(db, s),
        ast::Node::DiscardStmt(s) => prepared::discard(db, s),
        ast::Node::DeclareCursorStmt(s) => cursors::declare(db, s),
        ast::Node::FetchStmt(s) => cursors::fetch(db, s),
        ast::Node::ClosePortalStmt(s) => cursors::close(db, s),

        // ── Unknown DDL — surface as an error ───────────────────────
        // Name the statement, never dump its tree.
        other => Err(DdlError::UnsupportedDdl(format!(
            "typedpg's migration interpreter does not support {} yet",
            crate::error::statement_name(other)
        ))),
    }
}
