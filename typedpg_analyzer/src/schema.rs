//! Checking a crate's queries against its migrations: what the `sql!` and
//! `copy_in!` macros and `typedpg_build`'s build script both do. They share
//! this code so that what the build script records is what the macro would
//! have found.
//!
//! Not a public API.

use std::path::{Path, PathBuf};

use typedpg_core::QualifiedName;
use typedpg_core::config::{FINITE_PARAMETER_TYPES, ResolvedConfig};

use crate::{AnalyzedCopyIn, AnalyzedQuery, PgCatalog, SimplifyOptions};

/// The settings of a database that the analysis reads from its catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisSettings {
    /// The types whose parameters are finite.
    pub finite: Vec<QualifiedName>,
    pub simplify: SimplifyOptions,
}

impl AnalysisSettings {
    pub fn of(config: &ResolvedConfig<'_>) -> Self {
        AnalysisSettings {
            // A parameter bound from a chrono date or timestamp is never
            // infinite.
            finite: FINITE_PARAMETER_TYPES
                .iter()
                .map(|t| QualifiedName::new("pg_catalog", *t))
                .filter(|q| !config.types.contains_key(q))
                .collect(),
            simplify: SimplifyOptions::from_config(&config.simplify),
        }
    }

    /// `catalog` with these settings applied.
    pub fn apply(&self, catalog: &PgCatalog) -> Result<PgCatalog, String> {
        let mut catalog = catalog.clone();
        catalog.assume_finite_parameters(&self.finite)?;
        catalog.set_simplify_options(self.simplify.clone());
        Ok(catalog)
    }
}

/// The directories a database's migrations are read from: its own, then the
/// `extra_migrations`.
pub fn migration_dirs(config: &ResolvedConfig<'_>, crate_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![config.migrations_dir(crate_dir)];
    dirs.extend(config.extra_migrations_dirs(crate_dir));
    dirs
}

/// A migration the catalog could not be built past.
#[derive(Debug, Clone)]
pub struct MigrationFailure {
    /// The full diagnostic: the statement's message, `--> file:line:col`,
    /// the snippet.
    pub full: String,
    /// The message's first line, for the one-line repeat.
    pub summary: String,
    /// The migration's path, as shown in the diagnostic.
    pub filename: String,
}

/// The catalog the migrations in `dirs` build, or the failure of the first
/// one that fails. `use_transaction` is the migration runner's setting:
/// whether it wraps each migration in a transaction.
pub fn build_catalog(
    dirs: &[&Path],
    crate_dir: &Path,
    use_transaction: bool,
) -> Result<Result<PgCatalog, MigrationFailure>, String> {
    apply_migrations(&collect_migration_files(dirs, crate_dir)?, use_transaction)
}

/// [`build_catalog`], from the migrations [`collect_migration_files`] read.
pub fn apply_migrations(
    migrations: &[(String, String)],
    use_transaction: bool,
) -> Result<Result<PgCatalog, MigrationFailure>, String> {
    let mut catalog =
        PgCatalog::new().map_err(|e| format!("failed to load embedded PG catalog seed: {e}"))?;
    catalog.set_migrations_use_transaction(use_transaction);
    for (filename, sql) in migrations {
        if let Err(e) = catalog.apply_migration(filename, sql) {
            let full = e.to_string();
            let summary = full.lines().next().unwrap_or_default().to_owned();
            return Ok(Err(MigrationFailure {
                full,
                summary,
                filename: filename.clone(),
            }));
        }
    }
    Ok(Ok(catalog))
}

/// Collect all migration SQL files from the given directories.
///
/// Returns `(path, content)` pairs sorted by file name (whatever the
/// directory), `path` in the form diagnostics show.
pub fn collect_migration_files(
    dirs: &[&Path],
    crate_dir: &Path,
) -> Result<Vec<(String, String)>, String> {
    let mut files = Vec::new();

    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("failed to read migrations dir '{}': {e}", dir.display()))?;
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let name = path.to_string_lossy().to_string();
            if name.ends_with(".sql") && !name.ends_with(".down.sql") {
                // Shown in diagnostics (`--> migrations/0002_more.sql:9:12`):
                // the path from the crate root when it is under it, as
                // rustc's own paths are.
                let filename = display_path(&path, crate_dir);
                // A file edited on Windows starts with a BOM, which the
                // parser rejects as a syntax error.
                let content = typedpg_core::migration_marker::strip_bom(
                    &std::fs::read_to_string(&path).map_err(|e| {
                        format!("failed to read migration '{}': {e}", path.display())
                    })?,
                )
                .to_owned();
                files.push((entry.file_name(), filename, content));
            }
        }
    }

    // The migrations are applied in the order the runner applies them: by
    // their numeric prefix, not by their name.
    files.sort_by(|a, b| {
        typedpg_core::migrations::compare_migration_names(
            &a.0.to_string_lossy(),
            &b.0.to_string_lossy(),
        )
    });
    Ok(files
        .into_iter()
        .map(|(_, path, sql)| (path, sql))
        .collect())
}

/// `path` relative to the crate being compiled when it is under it — the
/// form rustc prints its own source paths in — else as configured.
pub fn display_path(path: &Path, crate_dir: &Path) -> String {
    let shown = path
        .strip_prefix(crate_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned();
    shown.strip_prefix("./").map(str::to_owned).unwrap_or(shown)
}

/// Why a statement was rejected.
#[derive(Debug, Clone)]
pub struct StatementError {
    pub message: String,
    /// The role it was checked as does not exist: a role the call site names
    /// is then what is wrong, not the statement.
    pub unknown_role: bool,
}

impl StatementError {
    fn new(message: String) -> Self {
        StatementError {
            message,
            unknown_role: false,
        }
    }
}

/// Analyze the query `sql` as each of `roles`, or as the schema's owner
/// without any.
///
/// The analysis returned is the first role's: its search path decides what
/// an unqualified name means, and so the types of the columns and
/// parameters. Every role must resolve the statement to the same types; a
/// difference means the roles' search paths resolve an unqualified name to
/// different objects.
pub fn analyze_query(
    catalog: &PgCatalog,
    sql: &str,
    roles: &[String],
) -> Result<AnalyzedQuery, StatementError> {
    analyze_as_each(
        catalog,
        roles,
        || catalog.analyze(sql),
        |role| catalog.analyze_as(sql, role),
        |first_role, first, role, analysis| {
            crate::first_difference(first, analysis).map(|d| d.message(first_role, role))
        },
    )
}

/// Analyze the `copy_in!` target `target` as each of `roles`, as
/// [`analyze_query`] does a query.
pub fn analyze_copy_in(
    catalog: &PgCatalog,
    target: &str,
    roles: &[String],
) -> Result<AnalyzedCopyIn, StatementError> {
    analyze_as_each(
        catalog,
        roles,
        || catalog.analyze_copy_in(target),
        |role| catalog.analyze_copy_in_as(target, role),
        |first_role, first, role, analysis| {
            (first.copy_sql != analysis.copy_sql).then(|| {
                format!(
                    "copy target resolves differently for roles {first_role:?} and {role:?}: \
                     `{}` for the first and `{}` for the second (the roles' search_path \
                     settings differ)",
                    first.copy_sql, analysis.copy_sql
                )
            })
        },
    )
}

fn analyze_as_each<T, E: std::fmt::Display>(
    catalog: &PgCatalog,
    roles: &[String],
    as_owner: impl FnOnce() -> Result<T, E>,
    as_role: impl Fn(&str) -> Result<T, E>,
    difference: impl Fn(&str, &T, &str, &T) -> Option<String>,
) -> Result<T, StatementError> {
    if roles.is_empty() {
        return as_owner().map_err(|e| StatementError::new(e.to_string()));
    }
    let mut analyses = Vec::with_capacity(roles.len());
    for role in roles {
        analyses.push(as_role(role).map_err(|e| StatementError {
            message: e.to_string(),
            unknown_role: !catalog.role_exists(role),
        })?);
    }
    for (role, analysis) in roles.iter().zip(&analyses).skip(1) {
        if let Some(message) = difference(&roles[0], &analyses[0], role, analysis) {
            return Err(StatementError::new(message));
        }
    }
    Ok(analyses.swap_remove(0))
}
